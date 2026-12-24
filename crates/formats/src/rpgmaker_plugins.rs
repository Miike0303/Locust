//! The texts that known plugins show, kept in their parameters in `js/plugins.js`.
//! That file is JavaScript with one JSON list. A parameter is a string that can hold more
//! JSON, on several levels, so an edit replaces single parameters and leaves the rest as it is.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::de::IgnoredAny;
use serde_json::from_str;

use locust_core::backup::RevisionOriginal;
use locust_core::error::Result;
use locust_core::extraction::InjectionReport;
use locust_core::models::StringEntry;

use crate::rpgmaker_mv::rewrap_to_source_width;
use crate::util::parse_err;

const FILE: &str = "plugins.js";
const ID_PREFIX: &str = "plugins.js#plugins#";
/// Lists and structures inside parameters go no deeper than this in any known plugin:
/// strings with JSON inside each other, and open brackets in one of them.
const MAX_NESTING: usize = 16;

/// Where a plugin keeps texts: the start of the path and the names that follow it.
/// `#` is any number, and `~` marks a text that the editor keeps as a JSON string.
type Places = &'static [(&'static str, &'static str)];

/// Only texts that the plugin shows and never compares: a translated symbol, file name or
/// quest type would stop the game or hide its content.
const PLUGINS: &[(&str, Places)] = &[
    (
        "AnotherNewGame",
        &[("", "name"), ("anotherDataList/#/", "name")],
    ),
    (
        "GamepadConfig",
        &[(
            "",
            "Button Name|Cancel Button|Cancel Help|Command Name|Finish Config|\
             Finish Help|Menu Button|Menu Help|OK Button|OK Help|PageDown Button|\
             PageDown Help|PageUp Button|PageUp Help|Reset Default|Reset Help|\
             Shift Button|Shift Help",
        )],
    ),
    (
        "GetInformation",
        &[(
            "",
            "Abp Down Text|Abp Up Text|Class Lv Down Text|Class Lv Up Text|\
             Exp Down Text|Exp Up Text|Formation Lv Max Text|Formation Lv Up Text|\
             Get Gold Text|Get Item Text|Get Item Text Num|Get Skill Text|\
             Lost Gold Text|Lost Item Text|Lost Item Text Num|Lost Skill Text|\
             Lv Down Text|Lv Up Text|Param Down Text|Param Up Text",
        )],
    ),
    (
        "PKD_SimpleQuestSystem",
        &[
            ("", "menuCommandText"),
            (
                "sqsQuests/#/",
                "title|titleForList|tasks/#|descriptions/#|descriptions/#~",
            ),
            ("tasksListSettings/", "emptyListText"),
        ],
    ),
    (
        "VisuMZ_0_CoreEngine",
        &[
            ("ButtonAssist/", "CancelText|OkText|SwitchActorText"),
            ("CustomParam/#/", "ParamName"),
            ("Gold/", "GoldOverlap"),
            (
                "KeyboardInput/",
                "Finish|Keyboard|Manual|NameInputMessage~|PageChange",
            ),
            ("MenuLayout/GameEnd/CommandList/#/", "TextStr"),
            ("Param/", "SParamVocab#|XParamVocab#"),
            ("TitleCommandList/#/", "TextStr"),
        ],
    ),
    (
        "VisuMZ_1_BattleCore",
        &[
            (
                "ActorCmd/",
                "HelpAutoBattle|HelpEscape|HelpItem|HelpParty|HelpSkillType",
            ),
            (
                "AutoBattle/",
                "AutoBattleMsg|StartName|StyleName|StyleOFF|StyleON",
            ),
            ("BattleLog/", "StartTurnMsg"),
            ("HpGauge/", "Name"),
            ("MultiTarget/", "AllActorsText|AllEnemiesText"),
            (
                "PartyCmd/",
                "ActiveTpbOptionsMessage|HelpAutoBattle|HelpEscape|HelpFight|HelpOptions",
            ),
        ],
    ),
    (
        "VisuMZ_1_ItemsEquipsCore",
        &[
            (
                "Categories/",
                "AlwaysUsable|BattleUsable|Consumable|FieldUsable|HiddenItemA|HiddenItemB|\
                 NeverUsable|Nonconsumable",
            ),
            (
                "EquipScene/",
                "CursedTextPopup~|RemoveEquipText|buttonAssistRemove",
            ),
            ("ItemScene/", "buttonAssistCategory"),
            ("New/", "Text"),
            ("ShopScene/", "CmdCancelRename"),
            (
                "StatusWindow/",
                "ArmorType|DamageType|DamageType#|Effects|ElementNone|ElementWeapon|\
                 HitType#|LabelApply|LabelConsume|LabelDamageHP|LabelDamageMP|\
                 LabelDamageTP|LabelElement|LabelHitType|LabelRecoverHP|LabelRecoverMP|\
                 LabelRecoverTP|LabelRemove|LabelRepeats|LabelSelfGainTP|LabelSpeed|\
                 LabelSuccessRate|Occasion#|Occasions|Scope|Scope#|ScopeAlliesButUser|\
                 ScopeAllyOrEnemy|ScopeEnemyOrAlly|ScopeRandomAllies|ScopeRandomAny|\
                 ScopeRandomEnemies|Speed#|SpeedNeg#|WeaponType",
            ),
        ],
    ),
    (
        "VisuMZ_1_MainMenuCore",
        &[("CommandList/#/", "TextStr"), ("Playtime/", "Time")],
    ),
    (
        "VisuMZ_1_OptionsCore",
        &[
            ("Categories/#/", "Name"),
            ("Categories/#/List/#/", "TextStr"),
            ("OptionsSettings/", "buttonAssistCategory"),
            (
                "Rebind/",
                "buttonFmt|buttonForbidden~|cancel|cancelAssist|confirmAssist|down|dpadFmt|\
                 escape|menu|noGamepadFound~|ok|pagedown|pageup|pressForbidden~|\
                 pressGamepad~|pressKeyboard~|removeAssist|resetAssist|selectGamepad~|\
                 selectKeyboard~|shift|tab|up",
            ),
        ],
    ),
    (
        "VisuMZ_1_SaveCore",
        &[
            (
                "AutosaveConfirm/",
                "VocabAutosaveFailure|VocabAutosaveSuccess",
            ),
            ("AutosaveOption/", "Name"),
            ("Save/", "VocabLockedSaveSlot"),
            (
                "SaveConfirm/",
                "VocabLoadFailure|VocabSaveFailure|VocabSaveSuccess",
            ),
            ("SaveMenu/", "LatestText"),
        ],
    ),
    (
        "VisuMZ_2_QuestSystem",
        &[
            ("Categories/#/", "CategoryName"),
            (
                "Categories/#/Quests/#/",
                "Title|Difficulty|From|Location|Description/#~|Objectives/#~|Rewards/#~|\
                 Subtext/#~|Quotes/#~",
            ),
            (
                "General/",
                "ButtonAssistCollapse|ButtonAssistExpand|ButtonAssistPageUpDown|\
                 CommandWindow_Completed_Text|CommandWindow_Failed_Text|\
                 CommandWindow_Known_Text|EmptyTitleLabel|LogEmpty~|LogFmt~|NoQuestListed|\
                 questButtonAssistActive|questButtonAssistInactive",
            ),
            ("Label/", "Text"),
            ("MainMenu/", "Name"),
            ("Tracker/", "PositionName|ShowName|TrackerFmt~"),
        ],
    ),
    (
        "VisuMZ_3_VictoryAftermath",
        &[
            ("LevelUp/", "LevelUpQuotes/#~|NewSkillQuotes/#~"),
            (
                "Vocab/",
                "ContinueFmt|KeyCancel|KeyOK|LvFmt|LvUp|NewSkill|RewardItems|Victory",
            ),
        ],
    ),
    (
        "YEP_BattleEngineCore",
        &[(
            "",
            "All Help Text|Allies Help Text|Ally Help Text|Enemies Help Text|\
             Enemy Help Text|Random Help Text|User Help Text",
        )],
    ),
    (
        "YEP_EquipCore",
        &[("", "Empty Text|Finish Command|Remove Text")],
    ),
    (
        "YEP_ItemCore",
        &[(
            "",
            "Add Buff|Add State|Recovery Format|Remove Buff|Remove State|Use Command",
        )],
    ),
    (
        "YEP_ItemSynthesis",
        &[(
            "",
            "Amount Text|Armor Command|Collected Recipes|Crafted Armors|Crafted Items|\
             Crafted Weapons|Finish Command|Ingredients Text|Item Command|\
             Mask Help Text|Mask Text|Synthesis Command|Weapon Command",
        )],
    ),
    (
        "YEP_OptionsCore",
        &[
            ("", "AllCommand|AllHelpDesc~|ExitCommand|ExitHelpDesc~"),
            ("OptionsCategories/#/", "Name|HelpDesc~"),
            ("OptionsCategories/#/OptionsList/#/", "Name|HelpDesc~"),
        ],
    ),
    (
        "YEP_QuestJournal",
        &[
            ("", "Quest Command"),
            (
                "Quest #/",
                "Title|Difficulty|From|Location|Description/#~|Objectives List/#~|\
                 Rewards List/#~|Subtext/#~",
            ),
            (
                "Quest Category Window/",
                "All Text|Available Text|Completed Text|Failed Text|Cancel Text",
            ),
            ("Quest List Window/", "Read Quest|Cancel"),
            ("Quest Title Window/", "No Quest Title"),
            ("Quest Data Window/", "No Data Text~|Quest Data Format~"),
        ],
    ),
    (
        "YEP_SaveCore",
        &[(
            "",
            "Confirm No|Confirm Yes|Delete Command|Delete Help|Delete Text|\
             Empty Game Text|Gold Count|Invalid Game Text|Load Command|Load Help|\
             Load Text|Playtime|Save Command|Save Count|Save Help|Save Text|Select Help",
        )],
    ),
    (
        "YEP_ShopMenuCore",
        &[(
            "",
            "Add Buff|Add State|Cannot Equip|Recovery Format|Remove Buff|Remove State",
        )],
    ),
    (
        "YEP_StatusMenuCore",
        &[(
            "",
            "Attributes Command|Elements Command|Experience Text|General Command|\
             Graph Text|Parameters Command|Parameters Text|States Command|Total Format|\
             cev Name|cnt Name|cri Name|eva Name|exr Name|fdr Name|grd Name|hit Name|\
             hrg Name|mcr Name|mdr Name|mev Name|mrf Name|mrg Name|pdr Name|pha Name|\
             rec Name|tcr Name|tgr Name|trg Name",
        )],
    ),
    (
        "YEP_VictoryAftermath",
        &[(
            "",
            "Battle Drops Text|Battle Results Text|Gained EXP Text|Level Up Text|\
             Max Level Text",
        )],
    ),
    (
        "kzmz_OptionCustomize",
        &[
            ("Categories/#/", "categoryName"),
            (
                "Options/#/",
                "name|switchTextMapping/true|switchTextMapping/false|textMapping/#",
            ),
        ],
    ),
];

fn places(plugin: &str) -> Places {
    // These extensions hold more quests of the same plugin.
    let plugin = if plugin.starts_with("YEP_X_MoreQuests") {
        "YEP_QuestJournal"
    } else {
        plugin
    };
    let known = PLUGINS.iter().find(|(name, _)| *name == plugin);
    known.map_or(&[], |(_, places)| *places)
}

/// `Quests:arraystruct/3/Title:str` is `Quests/#/Title` in [`places`].
fn place(path: &str) -> String {
    let mut place = String::with_capacity(path.len());
    for (index, step) in path.split('/').enumerate() {
        if index > 0 {
            place.push('/');
        }
        let (name, mark) = step
            .strip_suffix('~')
            .map_or((step, ""), |name| (name, "~"));
        for c in name.split(':').next().unwrap_or_default().chars() {
            if !c.is_ascii_digit() {
                place.push(c);
            } else if !place.ends_with('#') {
                place.push('#');
            }
        }
        place.push_str(mark);
    }
    place
}

/// The tags that Yanfly's and VisuStella's windows replace.
const TAGS: &[&str] = &[
    "b",
    "br",
    "caps",
    "center",
    "colorlock",
    "i",
    "left",
    "line break",
    "right",
    "up",
    "wordwrap",
];

/// Where `end` starts near the start of `text`. No code or tag is longer.
fn find_near(text: &str, end: &str) -> Option<usize> {
    let mut near = text.as_bytes().windows(end.len()).take(2000);
    near.position(|bytes| bytes == end.as_bytes())
}

/// The parts of a text that the plugin replaces, such as `%1`, `_name`, `[[Title]]`, `<br>`
/// and `\EVAL{...}`, and whether there are words besides them and the control codes.
fn replaced_parts(text: &str) -> (Vec<&str>, bool) {
    let mut parts = Vec::new();
    let mut words = false;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let run = |start: usize, wanted: fn(&u8) -> bool| {
            start + rest.bytes().skip(start).take_while(wanted).count()
        };
        let mut length = c.len_utf8();
        let mut part = None;
        match c {
            '\\' => {
                let letters = run(1, u8::is_ascii_alphabetic);
                length = match rest[1..].chars().next() {
                    Some(c) if letters == 1 => 1 + c.len_utf8(),
                    _ => letters,
                };
                let end = match rest.as_bytes().get(length) {
                    Some(b'[') if letters > 1 => find_near(&rest[length..], "]"),
                    Some(b'{') if letters > 1 => find_near(&rest[length..], "}"),
                    _ => None,
                };
                if let Some(end) = end {
                    let argument = &rest[length + 1..length + end];
                    length += end + 1;
                    // A colour or an icon can move or go, but code or a name cannot.
                    if !argument.bytes().all(|byte| byte.is_ascii_digit()) {
                        part = Some(length);
                    }
                }
            }
            '%' => part = Some(run(1, u8::is_ascii_digit)).filter(|&end| end > 1),
            // The file name of a sound.
            '_' if rest
                .get(1..4)
                .is_some_and(|code| code.eq_ignore_ascii_case("se[")) =>
            {
                part = find_near(rest, "]").map(|end| end + 1);
            }
            '_' => {
                let name = run(1, u8::is_ascii_lowercase);
                part = (name > 1).then(|| run(name, u8::is_ascii_digit));
            }
            '[' if rest.starts_with("[[") => part = find_near(rest, "]]").map(|end| end + 2),
            '<' => {
                part = find_near(rest, ">").map(|end| end + 1).filter(|&end| {
                    let tag = rest[1..end - 1].trim_start_matches('/');
                    TAGS.contains(&tag.to_ascii_lowercase().as_str())
                });
            }
            _ => words |= c.is_alphabetic(),
        }
        if let Some(end) = part {
            parts.push(&rest[..end]);
            length = end;
        }
        rest = &rest[length..];
    }
    parts.sort_unstable();
    (parts, words)
}

/// `text` as a JSON string. Older engines stop at U+2028 and U+2029 inside a string.
fn literal(text: &str) -> String {
    serde_json::Value::from(text)
        .to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Gives the path and the text of a string; gets the new text, if it changes.
type Visit<'a> = dyn FnMut(&str, &str) -> Option<String> + 'a;

enum Step {
    Key(Option<String>),
    Index(usize),
}

/// Call `visit` for the strings in `json`, which was checked before. The new JSON, if any
/// string changed: everything outside the changed strings is copied as it is.
fn rewrite(json: &str, path: &str, nesting: usize, visit: &mut Visit) -> Option<String> {
    let mut output = String::new();
    let mut copied = 0;
    let mut open: Vec<Step> = Vec::new();
    let mut at = 0;
    while let Some(byte) = json.as_bytes().get(at) {
        if open.len() > MAX_NESTING {
            break;
        }
        match byte {
            b'{' => open.push(Step::Key(None)),
            b'[' => open.push(Step::Index(0)),
            b'}' | b']' => {
                open.pop();
            }
            b',' => match open.last_mut() {
                Some(Step::Key(key)) => *key = None,
                Some(Step::Index(index)) => *index += 1,
                None => {}
            },
            b'"' => {
                let start = at;
                at += 1;
                while json.as_bytes().get(at).is_some_and(|&byte| byte != b'"') {
                    at += 1 + usize::from(json.as_bytes()[at] == b'\\');
                }
                at += 1;
                // Half of a surrogate pair cannot be decoded. No text has one.
                let text = from_str::<String>(json.get(start..at)?);
                if let Some(Step::Key(key @ None)) = open.last_mut() {
                    *key = Some(text.unwrap_or_default());
                } else if let Ok(text) = text {
                    let mut path = path.to_string();
                    for step in &open {
                        if !path.is_empty() {
                            path.push('/');
                        }
                        match step {
                            Step::Key(key) => path.push_str(key.as_deref().unwrap_or_default()),
                            Step::Index(index) => path.push_str(&index.to_string()),
                        }
                    }
                    if let Some(new) = rewrite_text(&text, &path, nesting, visit) {
                        output.push_str(&json[copied..start]);
                        output.push_str(&literal(&new));
                        copied = at;
                    }
                }
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    (copied > 0).then(|| output + &json[copied..])
}

fn rewrite_text(text: &str, path: &str, nesting: usize, visit: &mut Visit) -> Option<String> {
    match text.trim_start().bytes().next() {
        Some(b'{' | b'[') if from_str::<IgnoredAny>(text).is_ok() => {
            if nesting == MAX_NESTING {
                return None;
            }
            return rewrite(text, path, nesting + 1, visit);
        }
        Some(b'"') => {
            let inner = from_str::<String>(text).ok();
            let new = inner.and_then(|inner| visit(&format!("{path}~"), &inner));
            if let Some(new) = new {
                return Some(literal(&new));
            }
        }
        _ => {}
    }
    visit(path, text)
}

/// Whether there is something to translate. The plugins compare some names with their own,
/// or run them as code.
fn is_offered(text: &str) -> bool {
    text != "Untitled"
        && !text.starts_with("<insert ")
        && !text.to_ascii_uppercase().contains("EVAL:")
        && replaced_parts(text).1
}

/// Call `visit` with the ID and the text of everything that [`places`] names. The new
/// content of the file, if any text changed.
fn rewrite_file(content: &str, visit: &mut Visit) -> Result<Option<String>> {
    if !PLUGINS.iter().any(|(name, _)| content.contains(name)) {
        return Ok(None);
    }
    let Some(start) = content
        .find("$plugins")
        .and_then(|at| Some(at + content[at..].find('[')?))
    else {
        return Ok(None);
    };
    // A plugin that adds code after the list does not make the list unreadable.
    let mut values = serde_json::Deserializer::from_str(&content[start..]).into_iter();
    let plugins: serde_json::Value = values
        .next()
        .transpose()?
        .ok_or_else(|| parse_err(FILE, "the list of plugins is empty".to_string()))?;
    let end = start + values.byte_offset();
    let known: Vec<(String, Places)> = plugins
        .as_array()
        .into_iter()
        .flatten()
        .map(|plugin| {
            let name = plugin["name"].as_str().unwrap_or_default();
            let name = name.rsplit('/').next().unwrap_or_default();
            let enabled = plugin["status"].as_bool() == Some(true);
            (name.to_string(), if enabled { places(name) } else { &[] })
        })
        .collect();
    if known.iter().all(|(_, places)| places.is_empty()) {
        return Ok(None);
    }
    let new = rewrite(&content[start..end], "", 0, &mut |path, text| {
        let (index, path) = path.split_once('/')?;
        let path = path.strip_prefix("parameters/")?;
        let (name, places) = known.get(index.parse::<usize>().ok()?)?;
        if places.is_empty() {
            return None;
        }
        let place = place(path);
        let shown = places.iter().any(|(start, names)| {
            place
                .strip_prefix(start)
                .is_some_and(|rest| names.split('|').any(|name| name == rest))
        });
        if !shown {
            return None;
        }
        visit(&format!("{ID_PREFIX}{index}#{name}#{path}"), text).filter(|new| new != text)
    });
    Ok(new.map(|new| format!("{}{new}{}", &content[..start], &content[end..])))
}

fn texts(content: &str) -> Result<Vec<(String, String)>> {
    let mut texts = Vec::new();
    // Some places name both forms of a text. A JSON string is visited without its quotes
    // first; the raw form would be the same text again.
    let mut decoded = String::new();
    rewrite_file(content, &mut |id, text| {
        if id.ends_with('~') {
            decoded = id.to_string();
        }
        let repeated = decoded.strip_suffix('~') == Some(id);
        if !repeated && is_offered(text) {
            texts.push((id.to_string(), text.to_string()));
        }
        None
    })?;
    Ok(texts)
}

fn decode(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|error| parse_err(FILE, error.to_string()))
}

/// The list of plugins of the game with this data folder.
pub(crate) fn file_beside(data_dir: &Path) -> PathBuf {
    data_dir.with_file_name("js").join(FILE)
}

pub(crate) fn is_plugin_row(entry: &StringEntry) -> bool {
    entry.id.starts_with(ID_PREFIX)
}

pub(crate) fn extract(file: &Path) -> Result<Vec<StringEntry>> {
    if !file.is_file() {
        return Ok(Vec::new());
    }
    let rows = texts(&decode(std::fs::read(file)?)?)?.into_iter();
    let rows = rows.map(|(id, text)| {
        let tag = if text.contains('\n') {
            "description"
        } else {
            "ui_label"
        };
        StringEntry::new(id, text, file.to_path_buf())
            .with_format_id("rpgmaker-mv")
            .with_tags(vec![tag.to_string()])
    });
    Ok(rows.collect())
}

/// Write the translated rows. After an earlier injection, `original` is the file of the
/// game: it says which texts there were. The live file stays the base, because the
/// languages registered since then are in it.
pub(crate) fn inject(
    file: &Path,
    rows: &[&StringEntry],
    original: Option<&RevisionOriginal>,
) -> Result<InjectionReport> {
    let mut report = InjectionReport {
        skip_reasons: BTreeMap::new(),
        files_modified: 0,
        strings_written: 0,
        strings_skipped: 0,
        warnings: Vec::new(),
        files_written: Vec::new(),
    };
    let live = if file.is_file() {
        decode(std::fs::read(file)?)?
    } else {
        String::new()
    };
    let known: HashMap<_, _> = match original {
        Some(original) => texts(&decode(original.read_bytes()?)?)?,
        None => texts(&live)?,
    }
    .into_iter()
    .collect();
    let mut wanted = known.clone();
    let mut changed = false;
    for row in rows {
        let reason = match (&row.translation, known.get(&row.id)) {
            (None, _) => "untranslated",
            (_, None) => "missing_target",
            (_, Some(current)) if *current != row.source => "source_changed",
            (Some(translation), _) if *translation == row.source && original.is_none() => {
                "unchanged"
            }
            (Some(translation), _) => {
                changed = true;
                let (parts, _) = replaced_parts(&row.source);
                if parts == replaced_parts(translation).0 {
                    // The lines of a layout such as "Level: %1" are not a paragraph.
                    let text = if parts.is_empty() && *translation != row.source {
                        rewrap_to_source_width(&row.source, translation)
                    } else {
                        translation.clone()
                    };
                    wanted.insert(row.id.clone(), text);
                    report.strings_written += 1;
                    continue;
                }
                "unsafe_controls"
            }
        };
        report.strings_skipped += 1;
        *report.skip_reasons.entry(reason.into()).or_default() += 1;
    }
    if !changed || (report.strings_written == 0 && original.is_none()) {
        return Ok(report);
    }
    let new = rewrite_file(&live, &mut |id, _| wanted.get(id).cloned())?;
    std::fs::write(file, new.unwrap_or(live))?;
    report.files_modified = 1;
    report.files_written.push(file.to_path_buf());
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(plugins: serde_json::Value) -> String {
        format!("// Generated by RPG Maker.\nvar $plugins =\n{plugins};\nvar after = [1];\n")
    }

    /// What the plugin editor writes for a list or a structure inside a parameter.
    fn nested(value: serde_json::Value) -> String {
        value.to_string()
    }

    fn quests() -> String {
        let note = |text: &str| nested(json!(text));
        let quest = nested(json!({
            "Title": "\\i[87]Lost ring",
            "Type": "Main Quests",
            "From": "\\tl{A0026}",
            "Description": nested(json!([note("Find the \"ring\".\nHurry up."), note("")])),
            "Show": "true",
        }));
        list(json!([
            {"name": "Other", "status": true, "parameters": {"Quest 1": quest}},
            {"name": "YEP_QuestJournal", "status": true, "description": "Quest Command",
             "parameters": {"Quest Command": "Quests", "Quest 12": quest}},
            {"name": "YEP_SaveCore", "status": false, "parameters": {"Load Command": "Load"}},
            {"name": "dir/VisuMZ_2_QuestSystem", "status": true, "parameters": {
                "Categories:arraystruct": nested(json!([nested(json!({
                    "CategoryName:str": "Side",
                    "Quests:arraystruct": nested(json!([nested(json!({
                        "Key:str": "ring", "Title:str": "Ring", "JS:func": note("return 'x';"),
                    }))])),
                }))])),
                "General:struct": nested(json!({"LogFmt:json": note("[[Title]]\nFrom: [[From]]")})),
            }},
            {"name": "VisuMZ_1_MainMenuCore", "status": true, "parameters": {
                "CommandList:arraystruct": nested(json!([
                    nested(json!({"Symbol:str": "quest", "TextStr:str": "Untitled"})),
                    nested(json!({"Symbol:str": "sleep", "TextStr:str": "Sleep"})),
                    nested(json!({"Symbol:str": "code", "TextStr:str": "\\C[1]Eval: $gameParty.name()"})),
                ])),
            }},
        ]))
    }

    const OFFERED: [(&str, &str); 7] = [
        (
            "1#YEP_QuestJournal#Quest 12/Description/0~",
            "Find the \"ring\".\nHurry up.",
        ),
        ("1#YEP_QuestJournal#Quest 12/Title", "\\i[87]Lost ring"),
        ("1#YEP_QuestJournal#Quest Command", "Quests"),
        (
            "3#VisuMZ_2_QuestSystem#Categories:arraystruct/0/CategoryName:str",
            "Side",
        ),
        (
            "3#VisuMZ_2_QuestSystem#Categories:arraystruct/0/Quests:arraystruct/0/Title:str",
            "Ring",
        ),
        (
            "3#VisuMZ_2_QuestSystem#General:struct/LogFmt:json~",
            "[[Title]]\nFrom: [[From]]",
        ),
        (
            "4#VisuMZ_1_MainMenuCore#CommandList:arraystruct/1/TextStr:str",
            "Sleep",
        ),
    ];

    fn offered() -> Vec<(String, String)> {
        OFFERED
            .iter()
            .map(|(id, text)| (format!("plugins.js#plugins#{id}"), text.to_string()))
            .collect()
    }

    #[test]
    fn only_texts_that_known_plugins_show_are_offered() {
        let mut found = texts(&quests()).unwrap();
        found.sort();
        assert_eq!(found, offered());
        // A file with another content has no texts, and a broken list is an error.
        assert!(texts("var other = 1;").unwrap().is_empty());
        assert!(texts("var $plugins = [{\"name\":").unwrap().is_empty());
        assert!(texts("var $plugins = [{\"name\":\"YEP_SaveCore\",").is_err());
    }

    fn inject_all(
        file: &Path,
        translate: impl Fn(&str) -> Option<String>,
    ) -> locust_core::extraction::InjectionReport {
        let mut rows = extract(file).unwrap();
        for row in &mut rows {
            row.translation = translate(&row.source);
        }
        inject(file, &rows.iter().collect::<Vec<_>>(), None).unwrap()
    }

    #[test]
    fn injection_changes_nothing_but_the_translated_texts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let original = format!(
            "\u{feff}{}",
            quests().replace("\"status\":", "\"status\" :\t")
        );
        std::fs::write(&file, &original).unwrap();
        let report = inject_all(&file, |text| match text {
            "Find the \"ring\".\nHurry up." => Some("Busca \"anillos\".\n\u{2028}Ya.".into()),
            "Sleep" => Some("Dormir \\ {[".into()),
            _ => None,
        });
        assert_eq!((report.strings_written, report.files_modified), (2, 1));
        assert_eq!(report.skip_reasons["untranslated"], 5);
        assert_eq!(report.files_written, std::slice::from_ref(&file));
        let changed = std::fs::read_to_string(&file).unwrap();
        // Older engines stop at this character inside a string.
        assert!(!changed.contains('\u{2028}'));
        let sources: Vec<_> = texts(&changed)
            .unwrap()
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        assert!(sources.contains(&"Busca \"anillos\".\n\u{2028}Ya.".to_string()));
        assert!(sources.contains(&"Dormir \\ {[".to_string()));
        // Undoing both texts gives the first file, byte for byte.
        inject_all(&file, |text| match text {
            "Dormir \\ {[" => Some("Sleep".into()),
            text if text.starts_with("Busca") => Some("Find the \"ring\".\nHurry up.".into()),
            _ => None,
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    }

    #[test]
    fn a_text_kept_as_a_json_string_is_offered_once() {
        let quest = nested(json!({
            "descriptions:strA": nested(json!([nested(json!("Ask \\N[6].")), "Go home."])),
        }));
        let content = list(json!([{"name": "PKD_SimpleQuestSystem", "status": true,
            "parameters": {"sqsQuests:structA": nested(json!([quest]))}}]));
        let id = "plugins.js#plugins#0#PKD_SimpleQuestSystem#sqsQuests:structA/0/descriptions:strA";
        assert_eq!(
            texts(&content).unwrap(),
            [
                (format!("{id}/0~"), "Ask \\N[6].".to_string()),
                (format!("{id}/1"), "Go home.".to_string()),
            ]
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        std::fs::write(&file, &content).unwrap();
        let mut rows = extract(&file).unwrap();
        rows[0].translation = Some("Pregunta a \\N[6].".to_string());
        // Wholly in quotes, so the file then holds what looks like a JSON string.
        rows[1].translation = Some("\"Vete.\"".to_string());
        let report = inject(&file, &rows.iter().collect::<Vec<_>>(), None).unwrap();
        assert_eq!(report.strings_written, 2);
        // A second injection knows the original, and must still change that text.
        let kept = dir.path().join("original.js");
        std::fs::write(&kept, &content).unwrap();
        let original = RevisionOriginal::capture(&kept).unwrap();
        rows[1].translation = Some("Vete ya.".to_string());
        inject(&file, &rows.iter().collect::<Vec<_>>(), Some(&original)).unwrap();
        let changed = texts(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let changed: Vec<&str> = changed.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(changed, ["Pregunta a \\N[6].", "Vete ya."]);
    }

    #[test]
    fn a_translation_that_loses_a_replaced_part_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        std::fs::write(&file, quests()).unwrap();
        let translate = |to: &'static str| {
            move |text: &str| text.starts_with("[[Title]]").then(|| to.to_string())
        };
        let report = inject_all(&file, translate("[[Título]]\nDe: [[From]]"));
        assert_eq!(report.skip_reasons["unsafe_controls"], 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), quests());
        let report = inject_all(&file, translate("De: [[From]]\n[[Title]]"));
        assert_eq!(report.strings_written, 1);
        for (text, parts, words) in [
            ("%1 <br>Level: <Empty> %12", vec!["%1", "%12", "<br>"], true),
            (
                "\\{[[Title]]\\}\n\\tl{A0020}\\c[4]",
                vec!["[[Title]]", "\\tl{A0020}"],
                false,
            ),
            (
                "_actorは\\I[_icon]_desc1\\C[6]",
                vec!["\\I[_icon]", "_actor", "_desc1"],
                true,
            ),
            ("_SE[Bell,90] _Se", vec!["_SE[Bell,90]"], true),
            ("\\EVAL{'a' + 1} _ [[", vec!["\\EVAL{'a' + 1}"], false),
            ("無題 100%", vec![], true),
        ] {
            assert_eq!(replaced_parts(text), (parts, words));
        }
    }
}
