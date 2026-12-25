//! Byte ranges for editable HTML values. The original document is never
//! reserialized: scripts, handlers, comments and inline formatting stay intact.
use std::collections::HashMap;
use std::ops::Range;

pub(super) struct Slot {
    pub range: Range<usize>,
    pub source: String,
    pub kind: String,
    /// The text is worth translating. A translation of it may not be, such as `5`.
    pub offered: bool,
}

fn tag_end(bytes: &[u8], mut pos: usize) -> Option<usize> {
    let mut quote = None;
    while pos < bytes.len() {
        match (quote, bytes[pos]) {
            (Some(q), b) if q == b => quote = None,
            (None, b'\'' | b'"') => quote = Some(bytes[pos]),
            (None, b'>') => return Some(pos + 1),
            _ => {}
        }
        pos += 1;
    }
    None
}

// Return the content end and the position after the matching closing tag.
fn raw_text_end(bytes: &[u8], lower: &str, mut search: usize, name: &str) -> (usize, usize) {
    let needle = format!("</{name}");
    while let Some(found) = lower[search..].find(&needle) {
        let index = search + found;
        let boundary = index + needle.len();
        if bytes.get(boundary).is_some_and(|b| {
            b.is_ascii_whitespace() || *b == b'>' || (name == "textarea" && *b == b'/')
        }) {
            return (index, tag_end(bytes, boundary).unwrap_or(bytes.len()));
        }
        search = boundary;
    }
    (bytes.len(), bytes.len())
}

fn push_slot(content: &str, range: Range<usize>, kind: String, slots: &mut Vec<Slot>) {
    let raw = &content[range.clone()];
    let start = range.start + raw.len() - raw.trim_start().len();
    let end = range.end - (raw.len() - raw.trim_end().len());
    if start >= end {
        return;
    }
    let source = decode_entities_in(&content[start..end], kind.starts_with("attr:"));
    slots.push(Slot {
        range: start..end,
        offered: super::is_translatable_text(&source),
        source,
        kind,
    });
}

/// Only these characters after `<` start a tag or a comment, as in `<b>`. The
/// browser shows any other `<`, as in `I <3 you`.
fn starts_markup(bytes: &[u8], pos: usize) -> bool {
    bytes[pos] == b'<'
        && bytes
            .get(pos + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'/' | b'!' | b'?'))
}

/// The handlers in a tag read its value, so they may compare it.
fn reads_value(tag: &str) -> bool {
    [".value", ".val(", "('value'", "(\"value\""]
        .iter()
        .any(|read| tag.contains(read))
}

/// The open elements. A damaged page can leave hundreds of thousands open, so what
/// is asked at every tag and text is counted instead of searched.
#[derive(Default)]
struct OpenTags {
    names: Vec<String>,
    counts: HashMap<String, usize>,
    skipped: usize,
}

impl OpenTags {
    fn push(&mut self, name: String) {
        self.skipped += usize::from(super::is_skip_tag(&name));
        *self.counts.entry(name.clone()).or_default() += 1;
        self.names.push(name);
    }

    fn truncate(&mut self, len: usize) {
        for name in self.names.drain(len..) {
            self.skipped -= usize::from(super::is_skip_tag(&name));
            if let Some(count) = self.counts.get_mut(&name) {
                *count -= 1;
            }
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.counts.get(name).is_some_and(|&count| count > 0)
    }

    /// The place of the innermost open element with this name.
    fn last_index(&self, name: &str) -> Option<usize> {
        self.contains(name)
            .then(|| self.names.iter().rposition(|open| open == name))
            .flatten()
    }

    fn first_index(&self, name: &str) -> Option<usize> {
        self.contains(name)
            .then(|| self.names.iter().position(|open| open == name))
            .flatten()
    }

    fn last(&self) -> Option<&str> {
        self.names.last().map(String::as_str)
    }
}

/// The slots to translate.
pub(super) fn scan(content: &str) -> Vec<Slot> {
    let mut slots = scan_all(content);
    slots.retain(|slot| slot.offered);
    slots
}

/// Every slot with text. Two versions of a page have the same ones.
pub(super) fn scan_all(content: &str) -> Vec<Slot> {
    let bytes = content.as_bytes();
    let lower = content.to_ascii_lowercase();
    let mut pos = 0;
    let mut stack = OpenTags::default();
    let mut slots = Vec::new();
    while pos < bytes.len() {
        if !starts_markup(bytes, pos) {
            let end = (pos + 1..bytes.len())
                .find(|&at| starts_markup(bytes, at))
                .unwrap_or(bytes.len());
            let in_head = stack.contains("head");
            if stack.skipped == 0 && (!in_head || stack.last() == Some("title")) {
                let kind = format!("text:{}", stack.last().unwrap_or("body"));
                push_slot(content, pos..end, kind, &mut slots);
            }
            pos = end;
            continue;
        }
        if content[pos..].starts_with("<!--") {
            pos = content[pos + 4..]
                .find("-->")
                .map_or(bytes.len(), |n| pos + 4 + n + 3);
            continue;
        }
        // Invalid/malformed angle brackets are left untouched.
        let Some(end) = tag_end(bytes, pos + 1) else {
            break;
        };
        let closing = bytes.get(pos + 1) == Some(&b'/');
        let mut name_start = pos + 1 + usize::from(closing);
        while name_start < end && bytes[name_start].is_ascii_whitespace() {
            name_start += 1;
        }
        let mut name_end = name_start;
        while name_end < end
            && (bytes[name_end].is_ascii_alphanumeric() || matches!(bytes[name_end], b'-' | b':'))
        {
            name_end += 1;
        }
        if name_end == name_start {
            pos = end;
            continue;
        }
        let name = lower[name_start..name_end].to_string();
        if closing {
            if let Some(index) = stack.last_index(&name) {
                stack.truncate(index);
            }
            pos = end;
            continue;
        }
        if matches!(name.as_str(), "script" | "style" | "xmp" | "iframe") {
            pos = raw_text_end(bytes, &lower, end, &name).1;
            continue;
        }
        // `</head>` is optional: an element that cannot be in the head ends it.
        if let Some(head) = stack.first_index("head") {
            let belongs_to_head = matches!(
                name.as_str(),
                "base"
                    | "basefont"
                    | "bgsound"
                    | "link"
                    | "meta"
                    | "noframes"
                    | "noscript"
                    | "template"
                    | "title"
            );
            if stack.names.len() == head + 1 && !belongs_to_head {
                stack.truncate(head);
            }
        }
        let suppressed = super::is_skip_tag(&name) || stack.skipped > 0;
        if !suppressed {
            // The value of a button is its label, unless the script reads it.
            let mut label = None;
            let mut is_button = false;
            let mut attr_pos = name_end;
            while attr_pos < end - 1 {
                while attr_pos < end - 1
                    && (bytes[attr_pos].is_ascii_whitespace() || bytes[attr_pos] == b'/')
                {
                    attr_pos += 1;
                }
                let begin = attr_pos;
                while attr_pos < end - 1
                    && !bytes[attr_pos].is_ascii_whitespace()
                    && !matches!(bytes[attr_pos], b'=' | b'>' | b'/')
                {
                    attr_pos += 1;
                }
                if begin == attr_pos {
                    attr_pos += 1;
                    continue;
                }
                let attr = &lower[begin..attr_pos];
                while attr_pos < end - 1 && bytes[attr_pos].is_ascii_whitespace() {
                    attr_pos += 1;
                }
                if bytes.get(attr_pos) != Some(&b'=') {
                    continue;
                }
                attr_pos += 1;
                while attr_pos < end - 1 && bytes[attr_pos].is_ascii_whitespace() {
                    attr_pos += 1;
                }
                let quote = bytes
                    .get(attr_pos)
                    .copied()
                    .filter(|b| matches!(b, b'"' | b'\''));
                if quote.is_some() {
                    attr_pos += 1;
                }
                let start = attr_pos;
                while attr_pos < end - 1
                    && match quote {
                        Some(q) => bytes[attr_pos] != q,
                        None => !bytes[attr_pos].is_ascii_whitespace() && bytes[attr_pos] != b'>',
                    }
                {
                    attr_pos += 1;
                }
                // Only quoted values are editable: inserting spaces in an
                // unquoted attribute could create additional attributes.
                if quote.is_some()
                    && matches!(
                        attr,
                        "alt" | "title" | "placeholder" | "aria-label" | "label"
                    )
                {
                    push_slot(content, start..attr_pos, format!("attr:{attr}"), &mut slots);
                }
                if attr == "value" && quote.is_some() {
                    label = Some(start..attr_pos);
                } else if attr == "type" {
                    is_button = matches!(&lower[start..attr_pos], "button" | "submit" | "reset");
                }
                if quote.is_some() {
                    attr_pos += 1;
                }
            }
            let is_label = name == "input" && is_button && !reads_value(&lower[pos..end]);
            if let Some(range) = label.filter(|_| is_label) {
                push_slot(content, range, "attr:value".into(), &mut slots);
            }
        }
        if name == "textarea" {
            let (text_end, close) = raw_text_end(bytes, &lower, end, &name);
            if !suppressed && !stack.contains("head") {
                // RCDATA decodes entities, but literal angle brackets are text.
                push_slot(content, end..text_end, "text:textarea".into(), &mut slots);
            }
            pos = close;
            continue;
        }
        let self_closing_foreign =
            matches!(name.as_str(), "svg" | "math") && content[pos..end].ends_with("/>");
        let void_element = matches!(
            name.as_str(),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "param"
                | "source"
                | "track"
                | "wbr"
        );
        if !self_closing_foreign && !void_element {
            stack.push(name);
        }
        pos = end;
    }
    slots
}

#[cfg(test)]
pub(super) fn decode_entities(value: &str) -> String {
    decode_entities_in(value, false)
}

fn decode_entities_in(value: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pos = 0;
    while let Some(offset) = value[pos..].find('&') {
        let start = pos + offset;
        out.push_str(&value[pos..start]);
        let rest = &value[start + 1..];
        let mut decoded = None;
        if let Some(number) = rest.strip_prefix('#') {
            let (digits, radix, prefix) = if number.starts_with(['x', 'X']) {
                (&number[1..], 16, 2)
            } else {
                (number, 10, 1)
            };
            let count = digits
                .bytes()
                .take_while(|b| {
                    if radix == 16 {
                        b.is_ascii_hexdigit()
                    } else {
                        b.is_ascii_digit()
                    }
                })
                .count();
            if count > 0 {
                let code = u32::from_str_radix(&digits[..count], radix).unwrap_or(0xfffd);
                let mut ch = if (0x80..=0x9f).contains(&code) {
                    markup5ever::data::C1_REPLACEMENTS[(code - 0x80) as usize]
                        .or_else(|| char::from_u32(code))
                        .unwrap()
                } else {
                    char::from_u32(code).unwrap_or('\u{fffd}')
                };
                if ch == '\0' {
                    ch = '\u{fffd}';
                }
                let consumed =
                    prefix + count + usize::from(digits.as_bytes().get(count) == Some(&b';'));
                decoded = Some((ch.to_string(), consumed));
            }
        } else {
            let length = rest
                .bytes()
                .take(33)
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b';')
                .count();
            for end in (1..=length).rev() {
                let name = &rest[..end];
                if let Some(&(first, second)) = markup5ever::data::NAMED_ENTITIES.get(name) {
                    if first == 0 {
                        continue;
                    }
                    if !name.ends_with(';')
                        && attribute
                        && rest
                            .as_bytes()
                            .get(end)
                            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'=')
                    {
                        continue;
                    }
                    let mut text = char::from_u32(first).unwrap().to_string();
                    if second != 0 {
                        text.push(char::from_u32(second).unwrap());
                    }
                    decoded = Some((text, end));
                    break;
                }
            }
        }
        if let Some((decoded, consumed)) = decoded {
            out.push_str(&decoded);
            pos = start + 1 + consumed;
        } else {
            out.push('&');
            pos = start + 1;
        }
    }
    out.push_str(&value[pos..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_page_with_many_open_tags_is_read_quickly() {
        let count = 200_000;
        let page = "<b>text</i>".repeat(count);
        let started = std::time::Instant::now();
        assert_eq!(scan(&page).len(), count);
        assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    }

    #[test]
    fn semicolonless_entities_follow_text_and_attribute_rules() {
        assert_eq!(
            decode_entities("Tom &amp Jerry &copy 2026"),
            "Tom & Jerry © 2026"
        );
        assert_eq!(
            decode_entities("Price &#65 and &#x42 next"),
            "Price A and B next"
        );
        assert_eq!(decode_entities("A &notin; B &notin C"), "A ∉ B ¬in C");
        assert_eq!(decode_entities("Use &ampere here"), "Use &ere here");
        assert_eq!(
            decode_entities_in("Use &ampere &copycat &amp= here", true),
            "Use &ampere &copycat &amp= here"
        );
        assert_eq!(
            decode_entities_in("Tom &amp Jerry &copy 2026 &amp;next", true),
            "Tom & Jerry © 2026 &next"
        );
    }

    #[test]
    fn only_a_letter_or_a_sign_after_the_bracket_starts_a_tag() {
        let html = "<p>I <3 you, don't go.</p><p>If 1 < 2 <b>or</b> 3 <= 4 it's fine</p><p>End <";
        let sources: Vec<_> = scan(html).into_iter().map(|slot| slot.source).collect();
        assert_eq!(
            sources,
            [
                "I <3 you, don't go.",
                "If 1 < 2",
                "or",
                "3 <= 4 it's fine",
                "End <"
            ]
        );
    }

    #[test]
    fn the_labels_of_input_buttons_are_offered() {
        let html = concat!(
            "<input type='button' value='Start game' onclick='go()'>",
            "<input value=\"Send it\" type=SUBMIT><input type=\"reset\" value=\"Clear all\">",
            // What the player types, a value that the script compares, and no text.
            "<input type='text' value='Some name'><input value='Other name'>",
            "<input type='button' value='Show more' onclick=\"if(this.value=='Show more') f()\">",
            "<input type='button' value='Buy it' onclick=\"act($(this).val())\">",
            "<input type='button' value=''>",
        );
        let slots = scan(html);
        let found: Vec<_> = slots.iter().map(|slot| slot.source.as_str()).collect();
        assert_eq!(found, ["Start game", "Send it", "Clear all"]);
        assert!(slots.iter().all(|slot| slot.kind == "attr:value"));
    }

    #[test]
    fn numeric_entities_apply_html_c1_and_invalid_scalar_replacements() {
        assert_eq!(
            decode_entities("Price &#128; or &#x80 next"),
            "Price € or € next"
        );
        assert_eq!(decode_entities_in("Price &#128", true), "Price €");
        assert_eq!(
            decode_entities("Invalid &#0; &#xD800; &#1114112;"),
            "Invalid � � �"
        );
        assert_eq!(
            decode_entities("Incomplete &#; &#x;"),
            "Incomplete &#; &#x;"
        );
    }

    #[test]
    fn textarea_rcdata_uses_only_its_matching_end_tag_or_eof() {
        for closing in [
            "</TeXtArEa>",
            "</textarea >",
            "</textarea/>",
            "</textarea ignored='>'>",
            "",
        ] {
            let text = "Hello <b>traveler</b> </textareax> &amp; friends";
            let html = format!("<textarea>{text}{closing}");
            let slots = scan(&html);
            assert_eq!(slots.len(), 1, "{html}");
            assert_eq!(
                slots[0].source,
                "Hello <b>traveler</b> </textareax> & friends"
            );
            assert_eq!(&html[slots[0].range.clone()], text);
            assert_eq!(slots[0].kind, "text:textarea");
        }
    }

    #[test]
    fn textarea_respects_suppressed_ancestors() {
        for tag in ["template", "noscript", "svg", "math", "head"] {
            let html = format!(
                "<{tag}><textarea placeholder='Hidden hint'>Hidden <b>literal</b> text</textarea></{tag}><p>Visible after control</p>"
            );
            let slots = scan(&html);
            let sources = slots
                .iter()
                .map(|slot| slot.source.as_str())
                .collect::<Vec<_>>();
            if tag == "head" {
                // A control cannot be in the head, so it starts the body.
                assert_eq!(
                    sources,
                    [
                        "Hidden hint",
                        "Hidden <b>literal</b> text",
                        "Visible after control"
                    ]
                );
            } else {
                assert_eq!(sources, ["Visible after control"], "{tag}");
            }
        }
    }

    #[test]
    fn self_closing_foreign_roots_do_not_hide_following_html_text() {
        for prefix in [
            "<svg/>",
            "<svg />",
            "<SVG aria-label='icon'/>",
            "<math/>",
            "<svg><path /></svg>",
        ] {
            let html = format!("{prefix}<p>Text after the icon</p>");
            let slots = scan(&html);
            assert_eq!(slots.len(), 1, "{html}");
            assert_eq!(slots[0].source, "Text after the icon", "{html}");
            assert_eq!(&html[slots[0].range.clone()], "Text after the icon");
        }
    }
}
