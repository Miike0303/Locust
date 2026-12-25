use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use crate::models::StringEntry;

pub(super) const MARKER: &str = "#html:";

pub(super) struct SavedRow<'a> {
    pub id: &'a str,
    pub file_path: &'a str,
    /// The text in the game, also in a pivot project.
    pub source: &'a str,
    pub translated: bool,
}

/// Saved ids of HTML rows whose id still starts with the page's full path, or
/// with the path as it was typed, by the id the plugin gives them now (the path
/// inside the game folder). Merging under the saved id keeps the row, its
/// translation and its history, also when the game was moved since. The second map
/// has the page of now for each page name in the saved ids.
pub(super) fn saved_html_ids<'a>(
    entries: &[StringEntry],
    saved: impl Iterator<Item = SavedRow<'a>>,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let incoming: HashMap<&str, &StringEntry> = entries
        .iter()
        .filter(|entry| entry.metadata.contains_key("html_start"))
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    // Page path inside the game -> where that page is now.
    let pages: HashMap<&str, String> = incoming
        .iter()
        .filter_map(|(id, entry)| {
            let (page, _) = id.rsplit_once(MARKER)?;
            Some((page, entry.file_path.display().to_string()))
        })
        .collect();
    if pages.is_empty() {
        return Default::default();
    }
    // The game's folder, ending in `/`.
    let here = pages
        .iter()
        .find_map(|(page, path)| Some(with_slashes(path).strip_suffix(page)?.to_string()));
    let page_here = |row: &SavedRow| {
        let path = with_slashes(row.file_path);
        Some(path.strip_prefix(here.as_deref()?)?.to_string())
    };
    let mut saved: Vec<SavedRow> = saved.collect();
    // The last of two rows for one text is taken.
    saved.sort_by_key(|row| (row.translated, row.id));
    let saved_ids: HashSet<&str> = saved.iter().map(|row| row.id).collect();
    // The other rows come from a folder that only their ids tell. Two pages can
    // share a name (`index.html`, `pages/index.html`), so take the folder that
    // explains the most pages.
    let elsewhere: HashSet<&str> = saved
        .iter()
        .filter(|row| page_here(row).is_none())
        .filter_map(|row| Some(row.id.rsplit_once(MARKER)?.0))
        .filter(|path| !pages.contains_key(path))
        .collect();
    let mut explained: HashMap<String, usize> = HashMap::new();
    for path in elsewhere {
        for folder in game_folders(path, &pages) {
            *explained.entry(folder).or_default() += 1;
        }
    }
    let folder = explained
        .into_iter()
        .max_by_key(|(folder, count)| (*count, Reverse(folder.len()), Reverse(folder.clone())))
        .map(|(folder, _)| folder);
    let mut page_names = HashMap::new();
    let ids = saved
        .iter()
        .filter_map(|row| {
            let (path, start) = row.id.rsplit_once(MARKER)?;
            let known = page_here(row);
            let page = match &known {
                Some(page) => page.clone(),
                None => with_slashes(path)
                    .strip_prefix(folder.as_deref()?)?
                    .to_string(),
            };
            let now = format!("{page}{MARKER}{start}");
            // An id with the path inside the game already has the name of its page.
            let file = with_slashes(row.file_path);
            let relative = file
                .strip_suffix(with_slashes(path).as_str())
                .is_some_and(|folder| folder.ends_with('/'));
            if known.is_some() || !relative {
                page_names.entry(path.to_string()).or_insert(page);
            }
            let entry = incoming.get(now.as_str())?;
            // A folder that was only worked out could belong to another game, or
            // the page could be another one: the text has to be the same.
            let same_row = known.is_some() || entry.source == row.source;
            // A saved id that is also the id of another page now stays with it.
            let free = !saved_ids.contains(now.as_str()) && !incoming.contains_key(row.id);
            (same_row && free).then(|| (now, row.id.to_string()))
        })
        .collect();
    (ids, page_names)
}

/// The folders, ending in `/`, inside which `path` is one of the game's pages.
fn game_folders(path: &str, pages: &HashMap<&str, String>) -> Vec<String> {
    let path = with_slashes(path);
    path.match_indices('/')
        .map(|(slash, _)| path.split_at(slash + 1))
        .filter(|(_, page)| pages.contains_key(page))
        .map(|(folder, _)| folder.to_string())
        .collect()
}

fn with_slashes(path: &str) -> String {
    path.replace('\\', "/")
}
