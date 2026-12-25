//! The messages of the `Vocab` script of RPG Maker VX Ace and VX: battle, shop, status and
//! save screens. The editor has no field for them, so translators edit this script.
//!
//! Only constants with one plain text count, directly in `module Vocab`:
//! `ActorDamage = "%s took %s damage!"`. No other code is read or changed.

use std::io::{Read, Write};
use std::ops::Range;

use crate::rpgmaker_vxa::MarshalValue;

/// More than any real script; a small file could unpack to much more.
const MAX_SCRIPT_BYTES: u64 = 16 << 20;

pub(crate) struct Message {
    pub name: String,
    pub text: String,
    /// The text with its quotes.
    range: Range<usize>,
}

/// The code of one script: `[number, name, compressed code]`.
fn code(script: &MarshalValue) -> Option<String> {
    let zipped = match script.as_array()?.get(2)?.value() {
        MarshalValue::BinaryString(bytes) => bytes.as_slice(),
        MarshalValue::Str(text) => text.as_bytes(),
        _ => return None,
    };
    let mut code = String::new();
    flate2::read::ZlibDecoder::new(zipped)
        .take(MAX_SCRIPT_BYTES)
        .read_to_string(&mut code)
        .ok()?;
    ((code.len() as u64) < MAX_SCRIPT_BYTES).then_some(code)
}

/// The text at the start of `code` and its length with quotes. `None` when Ruby would
/// build it at run time or when it has an escape that the game does not show as written.
fn literal(code: &str) -> Option<(String, usize)> {
    let quote = code.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let mut text = String::new();
    let mut chars = code.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|(_, c)| *c);
        match c {
            _ if c == quote => return Some((text, at + 1)),
            '\\' => {
                let escaped = next?;
                match escaped {
                    '\\' => text.push('\\'),
                    _ if escaped == quote => text.push(quote),
                    _ if quote == '\'' => text.extend(['\\', escaped]),
                    'n' => text.push('\n'),
                    '\'' | '#' => text.push(escaped),
                    _ => return None,
                }
                chars.next();
            }
            '#' if quote == '"' && matches!(next, Some('{' | '$' | '@')) => return None,
            _ => text.push(c),
        }
    }
    None
}

fn quoted(text: &str) -> String {
    let text = text.replace('\r', "").replace('\\', r"\\");
    let text = text.replace('"', "\\\"").replace('\n', r"\n");
    format!("\"{}\"", text.replace('#', r"\#"))
}

/// The values that `sprintf` puts in a message, such as `%s`, `%3d` and `%%`.
fn values(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        let after = &rest[start + 1..];
        let length = after
            .find(|c: char| !matches!(c, '-' | '+' | '#' | '*' | '$' | '.' | '0'..='9'))
            .unwrap_or(after.len());
        let letter = after[length..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '%');
        let end = start + 1 + length + usize::from(letter);
        found.push(&rest[start..end]);
        rest = &rest[end..];
    }
    found
}

/// Whether the game can show `translation` instead of `source`: `sprintf` stops the
/// game when the values are others, and gives them in the order of the original.
pub(crate) fn keeps_values(source: &str, translation: &str) -> bool {
    values(source) == values(translation)
}

/// Whether the texts of a line end on that line. Lines inside a longer text look like
/// code, and a new text there could break the script. When in doubt, the answer is no.
fn is_complete(line: &str) -> bool {
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(_) if c == '\\' => {
                chars.next();
            }
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None => match c {
                '#' => return true,
                '"' | '\'' | '`' => quote = Some(c),
                // `%q(...)` and `<<TEXT` hold texts too.
                '%' => return false,
                '<' if chars.peek() == Some(&'<') => return false,
                _ => {}
            },
        }
    }
    quote.is_none()
}

fn has_words(text: &str) -> bool {
    let mut words = text.to_string();
    for value in values(text) {
        words = words.replacen(value, "", 1);
    }
    words.contains(char::is_alphabetic)
}

fn messages_of(code: &str) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::new();
    let (mut inside, mut comment, mut start) = (false, false, 0);
    for line in code.split_inclusive('\n') {
        let line_start = start;
        start += line.len();
        if comment || line.starts_with("=begin") {
            comment = !line.starts_with("=end");
            continue;
        }
        let mut words = line.split_whitespace();
        match words.next() {
            Some("module") => inside = words.next() == Some("Vocab"),
            // The constants come first.
            Some("def" | "class" | "end") => inside = false,
            _ => {}
        }
        inside = inside && is_complete(line);
        if !inside {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let is_constant = name.starts_with(|c: char| c.is_ascii_uppercase())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        let value_start = line_start + line.len() - value.trim_start().len();
        let Some((text, length)) = literal(value.trim_start()).filter(|_| is_constant) else {
            continue;
        };
        let rest = value.trim_start()[length..].trim_start();
        if !(rest.is_empty() || rest.starts_with('#')) || !has_words(&text) {
            continue;
        }
        // The last value of a constant is the one that the game uses.
        messages.retain(|message| message.name != name);
        messages.push(Message {
            name: name.to_string(),
            text,
            range: value_start..value_start + length,
        });
    }
    messages
}

/// The messages of all scripts, with the position of their script.
pub(crate) fn messages(root: &MarshalValue) -> Vec<(usize, Message)> {
    let scripts = root.as_array().unwrap_or_default().iter().enumerate();
    scripts
        .filter_map(|(index, script)| Some((index, code(script)?)))
        .flat_map(|(index, code)| {
            let found = messages_of(&code);
            found.into_iter().map(move |message| (index, message))
        })
        .collect()
}

/// Write the translations that `translation(script, constant)` gives.
pub(crate) fn translate<'t>(
    root: &mut MarshalValue,
    translation: impl Fn(usize, &str) -> Option<&'t str>,
) {
    let MarshalValue::Array(scripts) = root.value_mut() else {
        return;
    };
    for (index, script) in scripts.iter_mut().enumerate() {
        let Some(mut code) = code(script) else {
            continue;
        };
        let mut changed = false;
        for message in messages_of(&code).iter().rev() {
            if let Some(text) = translation(index, &message.name) {
                code.replace_range(message.range.clone(), &quoted(text));
                changed = true;
            }
        }
        if !changed {
            continue;
        }
        let mut zip = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
        let zipped = zip.write_all(code.as_bytes()).and_then(|()| zip.finish());
        if let (Ok(zipped), MarshalValue::Array(fields)) = (zipped, script.value_mut()) {
            *fields[2].value_mut() = MarshalValue::BinaryString(zipped);
        }
    }
}
