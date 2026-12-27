use std::collections::{HashMap, HashSet};
use std::ops::Range;

use rusqlite::{params, Connection};

use super::html_ids::MARKER as HTML;
use super::strings::ImportRows;
use crate::export::ImportedTranslation;

/// Id and text of a row.
type Row<'a> = (&'a str, &'a str);

/// Where the saved rows are now, in the files that an update of the game changed.
#[derive(Default)]
pub(super) struct MovedRows {
    /// The saved id and the one that the same line has now.
    pub renamed: Vec<(String, String)>,
    /// Saved ids that name another line now, while their own line is gone.
    pub replaced: Vec<String>,
}

/// Many formats name a row by its place in the file (`script.rpy#12`), so one new
/// line changes the ids of all the lines after it. Finds the saved rows again by
/// their text and order; `file#place` is the only thing known about the ids. `pages`
/// has the name that a saved page of an HTML game has now. Without a `complete`
/// extraction, the rows of a part that has none now were not read.
pub(super) fn moved_rows<'a>(
    saved: impl Iterator<Item = Row<'a>>,
    now: impl Iterator<Item = Row<'a>>,
    pages: &'a HashMap<String, String>,
    complete: bool,
) -> MovedRows {
    let mut files: HashMap<File, (Vec<Row>, Vec<Row>)> = HashMap::new();
    for row in saved {
        if let Some(file) = File::of(row.0, pages) {
            files.entry(file).or_default().0.push(row);
        }
    }
    let mut new_files: HashMap<File, Vec<Row>> = HashMap::new();
    for row in now {
        if let Some(file) = File::of(row.0, pages) {
            match files.get_mut(&file) {
                Some((_, rows)) => rows.push(row),
                None => new_files.entry(file).or_default().push(row),
            }
        }
    }
    // The page of a game often has the version in its name.
    new_files.retain(|file, _| matches!(file, File::Page(_)));
    let mut gone = files
        .iter_mut()
        .filter(|(file, (_, now))| matches!(file, File::Page(_)) && now.is_empty());
    if let (Some((_, (_, rows))), None, 1) = (gone.next(), gone.next(), new_files.len()) {
        rows.extend(new_files.into_values().flatten());
    }
    let mut moved = MovedRows::default();
    for (mut saved, now) in files.into_values() {
        if !complete {
            let read: HashSet<&str> = now.iter().map(|row| part(row.0)).collect();
            saved.retain(|row| read.contains(part(row.0)));
        }
        moved.add_file(saved, now);
    }
    moved
}

impl MovedRows {
    fn add_file<'a>(&mut self, mut saved: Vec<Row<'a>>, mut now: Vec<Row<'a>>) {
        let places: HashMap<&str, &str> = now.iter().copied().collect();
        let mut rows = saved.iter();
        if now.is_empty() || rows.all(|(id, text)| places.get(id) == Some(text)) {
            return;
        }
        saved.sort_by_cached_key(|row| (place(place_name(row.0)), row.0));
        now.sort_by_cached_key(|row| (place(place_name(row.0)), row.0));

        // The same text of the same kind, as a number.
        let mut keys: HashMap<(String, &str), usize> = HashMap::new();
        let mut numbered = |rows: &[Row<'a>]| -> Vec<usize> {
            rows.iter()
                .map(|(id, text)| {
                    let next = keys.len();
                    *keys.entry((kind(id), *text)).or_insert(next)
                })
                .collect()
        };
        let (old, new) = (numbered(&saved), numbered(&now));
        let now_ids: HashMap<&str, usize> = now
            .iter()
            .enumerate()
            .map(|(row, (id, _))| (*id, row))
            .collect();
        // Whether the row still has its text at its place; `None` without the place.
        let stays: Vec<Option<bool>> = saved
            .iter()
            .map(|(id, text)| places.get(id).map(|now| now == text))
            .collect();
        let settled: Vec<(usize, usize)> = settled_rows(&old, &stays)
            .into_iter()
            .map(|row| (row, now_ids[saved[row].0]))
            .collect();
        let mut pairs = Pairs {
            of_saved: vec![None; old.len()],
            of_now: vec![None; new.len()],
        };
        let in_order = align(&old, &new, &settled);
        for &(from, to) in &in_order {
            pairs.join(from, to);
        }

        // Lines that changed places, and equal lines that nothing tells apart.
        let mut rest: HashMap<usize, (Vec<usize>, Vec<usize>)> = HashMap::new();
        for from in pairs.free_saved() {
            rest.entry(old[from]).or_default().0.push(from);
        }
        for to in pairs.free_now() {
            rest.entry(new[to]).or_default().1.push(to);
        }
        for (from, to) in rest.into_values() {
            pairs.join_same_ids(&from, &to, &saved, &now);
            pairs.join_in_order(&from, &to);
        }

        // An equal line must not take the place of a row that is still there.
        let unchanged = |row: &usize| stays[*row] == Some(true);
        let mut displaced = pairs.free_saved();
        displaced.retain(unchanged);
        while let Some(row) = displaced.pop() {
            let other = pairs.take_place(row, now_ids[saved[row].0]);
            displaced.extend(other.filter(unchanged));
        }

        // Between the same two lines, another text is the edited one.
        let mut edited: HashMap<(usize, String), (Vec<usize>, Vec<usize>)> = HashMap::new();
        for from in pairs.free_saved() {
            let gap = in_order.partition_point(|pair| pair.0 < from);
            let rows = edited.entry((gap, kind(saved[from].0))).or_default();
            rows.0.push(from);
        }
        for to in pairs.free_now() {
            let gap = in_order.partition_point(|pair| pair.1 < to);
            let rows = edited.entry((gap, kind(now[to].0))).or_default();
            rows.1.push(to);
        }
        for (from, to) in edited.into_values() {
            // Without any line in common, only the place itself tells something.
            if from.len() == to.len() && !in_order.is_empty() {
                pairs.join_in_order(&from, &to);
            } else {
                pairs.join_same_ids(&from, &to, &saved, &now);
            }
        }

        for (from, (id, _)) in saved.iter().enumerate() {
            match pairs.of_saved[from] {
                Some(to) if now[to].0 != *id => {
                    self.renamed.push((id.to_string(), now[to].0.to_string()));
                }
                None if places.contains_key(id) => self.replaced.push(id.to_string()),
                _ => {}
            }
        }
    }

    /// Removes the replaced rows, and gives the renamed ones their new id, also in
    /// their history and in the problems found in them.
    pub(super) fn apply(&self, conn: &Connection) -> rusqlite::Result<()> {
        {
            let mut delete = conn.prepare_cached("DELETE FROM strings WHERE id = ?1")?;
            let mut delete_issues =
                conn.prepare_cached("DELETE FROM validation_issues WHERE entry_id = ?1")?;
            for id in &self.replaced {
                delete.execute(params![id])?;
                delete_issues.execute(params![id])?;
            }
        }
        if self.renamed.is_empty() {
            return Ok(());
        }
        conn.execute_batch(
            "CREATE TEMP TABLE moved_rows (old TEXT PRIMARY KEY NOT NULL, new TEXT NOT NULL);",
        )?;
        {
            let mut insert =
                conn.prepare("INSERT INTO temp.moved_rows (old, new) VALUES (?1, ?2)")?;
            for (old, new) in &self.renamed {
                insert.execute(params![old, new])?;
            }
        }
        // The new id of a row is often the old id of the next one, so all of them
        // leave their place before any takes another.
        conn.execute_batch(
            "UPDATE strings SET id = char(1) || id
             WHERE id IN (SELECT old FROM temp.moved_rows);
             UPDATE strings
             SET id = (SELECT new FROM temp.moved_rows WHERE old = substr(strings.id, 2))
             WHERE id IN (SELECT char(1) || old FROM temp.moved_rows);
             UPDATE string_revisions
             SET entry_id = (SELECT new FROM temp.moved_rows WHERE old = entry_id)
             WHERE entry_id IN (SELECT old FROM temp.moved_rows);
             UPDATE validation_issues
             SET entry_id = (SELECT new FROM temp.moved_rows WHERE old = entry_id)
             WHERE entry_id IN (SELECT old FROM temp.moved_rows);
             DROP TABLE temp.moved_rows;",
        )
    }
}

/// The rows of the entries of a catalog that are not at their place any more. Only
/// a row with the same text is taken. A catalog can lack many rows of the project,
/// so an entry that is at its place stays there unless the catalog has all the rows
/// with its text, and a reviewed text does not give way to a moved entry.
pub(super) fn find_rows(catalog: &[ImportedTranslation], now: &ImportRows) -> Vec<Option<String>> {
    #[derive(Default)]
    struct Equal<'a> {
        entries: usize,
        in_place: usize,
        translation: Option<&'a str>,
        differ: bool,
    }

    let pages = HashMap::new();
    let has_text = |id: &str, text: &str| now.get(id).is_some_and(|row| row.0 == text);
    let mut groups: HashMap<_, Equal> = HashMap::new();
    let mut in_place = HashSet::new();
    for entry in catalog {
        let (id, text) = (entry.id.as_str(), entry.source.as_str());
        let group = groups
            .entry((File::of(id, &pages), kind(id), text))
            .or_default();
        group.entries += 1;
        if has_text(id, text) {
            group.in_place += 1;
            in_place.insert(id);
        }
        let translation = Some(entry.translation.as_str());
        group.differ |= group.entries > 1 && group.translation != translation;
        group.translation = translation;
    }
    let mut rows: HashMap<_, usize> = HashMap::new();
    for (id, (text, ..)) in now {
        let key = (File::of(id, &pages), kind(id), text.as_str());
        *rows.entry(key).or_default() += 1;
    }
    let moved = moved_rows(
        catalog
            .iter()
            .map(|entry| (entry.id.as_str(), entry.source.as_str())),
        now.iter()
            .map(|(id, (text, ..))| (id.as_str(), text.as_str())),
        &pages,
        false,
    );
    let moved: HashMap<&str, &str> = moved
        .renamed
        .iter()
        .map(|(old, new)| (old.as_str(), new.as_str()))
        .collect();

    let find = |entry: &ImportedTranslation| -> Option<&str> {
        let (id, text) = (entry.id.as_str(), entry.source.as_str());
        let mut new = *moved.get(id)?;
        if !has_text(new, text) {
            return None;
        }
        let group = &groups[&(File::of(id, &pages), kind(id), text)];
        if group.in_place == group.entries {
            return None;
        }
        // Whether the entry changes nothing there, and whether the text is reviewed.
        let text_of = |new: &str| {
            let (_, translation, status, _) = &now[new];
            let translation = translation.as_deref().unwrap_or_default();
            let same = translation.is_empty() || translation == entry.translation;
            (same, status == "reviewed" || status == "approved")
        };
        let equal_rows = rows.get(&(File::of(new, &pages), kind(new), text));
        if equal_rows != Some(&group.entries) {
            // Which of them is not certain: the entry must say the same as the others,
            // and not take the place of an entry or of another translation.
            if group.differ || in_place.contains(id) {
                return None;
            }
            while in_place.contains(new) {
                new = *moved.get(new)?;
            }
            if !has_text(new, text) || !text_of(new).0 {
                return None;
            }
        } else if text_of(new) == (false, true) {
            return None;
        }
        Some(new)
    };
    let mut found: Vec<Option<&str>> = catalog.iter().map(find).collect();

    // No entry goes to the row of another one that stays.
    let mut taken_by: HashMap<&str, usize> = HashMap::new();
    let mut staying = Vec::new();
    for (index, new) in found.iter().enumerate() {
        match new {
            Some(new) => {
                taken_by.insert(*new, index);
            }
            None => staying.push(index),
        }
    }
    while let Some(index) = staying.pop() {
        let id = catalog[index].id.as_str();
        if !in_place.contains(id) {
            continue;
        }
        if let Some(other) = taken_by.remove(id) {
            found[other] = None;
            staying.push(other);
        }
    }
    found.into_iter().map(|id| id.map(str::to_string)).collect()
}

struct Pairs {
    /// For each saved row, the row it is now.
    of_saved: Vec<Option<usize>>,
    /// For each row of now, the saved one.
    of_now: Vec<Option<usize>>,
}

impl Pairs {
    fn join(&mut self, from: usize, to: usize) {
        self.of_saved[from] = Some(to);
        self.of_now[to] = Some(from);
    }

    /// Pairs `from` with `to`, and returns the row that was there.
    fn take_place(&mut self, from: usize, to: usize) -> Option<usize> {
        let other = self.of_now[to];
        if let Some(other) = other {
            self.of_saved[other] = None;
        }
        self.join(from, to);
        other
    }

    fn free_saved(&self) -> Vec<usize> {
        let rows = 0..self.of_saved.len();
        rows.filter(|&row| self.of_saved[row].is_none()).collect()
    }

    fn free_now(&self) -> Vec<usize> {
        let rows = 0..self.of_now.len();
        rows.filter(|&row| self.of_now[row].is_none()).collect()
    }

    fn join_in_order(&mut self, from: &[usize], to: &[usize]) {
        let from = from.iter().filter(|&&row| self.of_saved[row].is_none());
        let to = to.iter().filter(|&&row| self.of_now[row].is_none());
        let pairs: Vec<_> = from.copied().zip(to.copied()).collect();
        for (from, to) in pairs {
            self.join(from, to);
        }
    }

    fn join_same_ids(&mut self, from: &[usize], to: &[usize], saved: &[Row], now: &[Row]) {
        // Two passages can have the same name: the whole id goes first.
        let whole: fn(&str) -> &str = |id| id;
        for name in [whole, stable_id] {
            let places: HashMap<&str, usize> =
                to.iter().map(|&row| (name(now[row].0), row)).collect();
            for &row in from {
                let to = places.get(name(saved[row].0)).copied();
                let free = |to: &usize| self.of_now[*to].is_none();
                if let (None, Some(to)) = (self.of_saved[row], to.filter(free)) {
                    self.join(row, to);
                }
            }
        }
    }
}

/// The rows that did not move: they have their text at their place, and so does the
/// nearest line with another text. That one tells apart a file whose ids are stable
/// from one with equal lines where all of them moved by one.
fn settled_rows(texts: &[usize], stays: &[Option<bool>]) -> Vec<usize> {
    let rows = 0..texts.len();
    let mut before: Vec<Option<bool>> = vec![None; texts.len()];
    let mut after = before.clone();
    for row in rows.clone().skip(1) {
        let same = texts[row - 1] == texts[row];
        before[row] = if same {
            before[row - 1]
        } else {
            stays[row - 1]
        };
    }
    for row in rows.clone().rev().skip(1) {
        let same = texts[row + 1] == texts[row];
        after[row] = if same { after[row + 1] } else { stays[row + 1] };
    }
    rows.filter(|&row| {
        let around = [before[row], after[row]];
        stays[row] == Some(true) && around.contains(&Some(true)) && !around.contains(&Some(false))
    })
    .collect()
}

/// The pairs of equal values that keep their order: the `known` ones and, between
/// them, those found from the ends and from the values that both lists have once.
fn align(old: &[usize], new: &[usize], known: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut pairs = known.to_vec();
    let mut todo = Vec::with_capacity(known.len() + 1);
    let (mut from, mut to) = (0, 0);
    for &(a, b) in known {
        todo.push((from..a, to..b));
        (from, to) = (a + 1, b + 1);
    }
    todo.push((from..old.len(), to..new.len()));
    while let Some((mut from, mut to)) = todo.pop() {
        while !from.is_empty() && !to.is_empty() && old[from.start] == new[to.start] {
            pairs.push((from.start, to.start));
            from.start += 1;
            to.start += 1;
        }
        while !from.is_empty() && !to.is_empty() && old[from.end - 1] == new[to.end - 1] {
            from.end -= 1;
            to.end -= 1;
            pairs.push((from.end, to.end));
        }
        let single = single_values(old, new, from.clone(), to.clone());
        if single.is_empty() {
            continue;
        }
        for (a, b) in single {
            pairs.push((a, b));
            todo.push((from.start..a, to.start..b));
            from.start = a + 1;
            to.start = b + 1;
        }
        todo.push((from, to));
    }
    pairs.sort_unstable();
    pairs
}

/// The values that both ranges have exactly once, without the ones that changed
/// places: the longest run in the same order.
fn single_values(
    old: &[usize],
    new: &[usize],
    from: Range<usize>,
    to: Range<usize>,
) -> Vec<(usize, usize)> {
    let mut found: HashMap<usize, ([usize; 2], (usize, usize))> = HashMap::new();
    for row in from {
        let (times, place) = found.entry(old[row]).or_default();
        times[0] += 1;
        place.0 = row;
    }
    for row in to {
        let (times, place) = found.entry(new[row]).or_default();
        times[1] += 1;
        place.1 = row;
    }
    let single = found.into_values().filter(|(times, _)| *times == [1, 1]);
    let mut single: Vec<(usize, usize)> = single.map(|(_, place)| place).collect();
    single.sort_unstable();

    // Per length, the run of that length that ends first, by its last pair.
    let mut ends: Vec<usize> = Vec::new();
    let mut previous = Vec::with_capacity(single.len());
    for (index, &(_, place)) in single.iter().enumerate() {
        let length = ends.partition_point(|&end| single[end].1 < place);
        previous.push(length.checked_sub(1).map(|shorter| ends[shorter]));
        if length == ends.len() {
            ends.push(index);
        } else {
            ends[length] = index;
        }
    }
    let mut run = Vec::with_capacity(ends.len());
    let mut last = ends.last().copied();
    while let Some(index) = last {
        run.push(single[index]);
        last = previous[index];
    }
    run.reverse();
    run
}

/// What holds the rows that are compared with each other.
#[derive(PartialEq, Eq, Hash)]
enum File<'a> {
    Named(&'a str),
    Page(&'a str),
    /// SugarCube numbers the passages again in each version; the name stays.
    Passage(&'a str),
}

impl<'a> File<'a> {
    fn of(id: &'a str, pages: &'a HashMap<String, String>) -> Option<Self> {
        if let Some((page, _)) = id.rsplit_once(HTML) {
            return Some(Self::Page(pages.get(page).map_or(page, String::as_str)));
        }
        let (file, place) = id.split_once('#')?;
        Some(match place.split_once('#') {
            Some((name, _)) if is_passage(file) => Self::Passage(name),
            _ => Self::Named(file),
        })
    }
}

fn is_passage(file: &str) -> bool {
    file.strip_prefix("passage_")
        .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
}

/// An id without the number of its passage.
fn stable_id(id: &str) -> &str {
    match id.split_once('#') {
        Some((file, place)) if is_passage(file) => place,
        _ => id,
    }
}

/// The part of an id after its file.
fn place_name(id: &str) -> &str {
    let place = id.rsplit_once(HTML).or_else(|| id.split_once('#'));
    place.map_or(id, |(_, place)| place)
}

/// The file that an id names, or the last one inside an archive.
fn part(id: &str) -> &str {
    let mut end = 0;
    let mut file = id;
    for name in id.split_inclusive('#') {
        end += name.len();
        // `12.2` is the second text of a line.
        let extension = name.trim_end_matches('#').rsplit_once('.');
        if extension.is_some_and(|(_, ext)| !ext.bytes().all(|b| b.is_ascii_digit())) {
            file = &id[..end];
        }
    }
    file.trim_end_matches('#')
}

/// An id without its numbers: two rows of the same kind differ only in their place.
fn kind(id: &str) -> String {
    let place = place_name(id);
    place.chars().filter(|c| !c.is_ascii_digit()).collect()
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Number(u64),
    Text(String),
}

/// The place in the file, comparable: line 9 comes before line 10.
fn place(id: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = id;
    while let Some(first) = rest.chars().next() {
        let number = first.is_ascii_digit();
        let end = rest
            .find(|c: char| c.is_ascii_digit() != number)
            .unwrap_or(rest.len());
        let (part, after) = rest.split_at(end);
        parts.push(match part.parse() {
            Ok(value) if number => Part::Number(value),
            _ => Part::Text(part.to_string()),
        });
        rest = after;
    }
    parts
}
