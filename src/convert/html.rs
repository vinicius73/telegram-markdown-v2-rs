use std::ops::Range;
use std::sync::OnceLock;

use markdown::mdast::Node;
use regex::Regex;

use super::{parse_gfm, SPOILER_MARK, U_END, U_START};
use crate::errors::Result;
use crate::types::UnsupportedTagsStrategy;

const TAGS_PATTERN: &str =
    r#"(?s)<!--.*?(?:-->|$)|<(/?)([a-zA-Z][a-zA-Z0-9-]*)(?:\s+(?:[^>"']|"[^"]*"|'[^']*')*)?\s*/?>"#;

enum Output {
    Keep,
    Literal,
    Marker(&'static str),
}

struct Tag<'a> {
    range: Range<usize>,
    name: &'a str,
    closing: bool,
    output: Output,
}

// GFM emits an inline tag as one HTML node, but a raw HTML block may contain
// several tags. Consume comments and quoted attributes before looking for another tag.
fn collect_tags<'a>(node: &Node, source: &'a str, tags: &mut Vec<Tag<'a>>) {
    static TAGS: OnceLock<Regex> = OnceLock::new();
    if let Node::Html(html) = node {
        let pos = html.position.as_ref().expect("parsed HTML has a position");
        let raw = &source[pos.start.offset..pos.end.offset];
        let re = TAGS.get_or_init(|| Regex::new(TAGS_PATTERN).unwrap());
        for cap in re.captures_iter(raw) {
            let Some(name) = cap.get(2) else { continue };
            let name = name.as_str();
            if !matches!(
                name,
                "u" | "ins" | "span" | "tg-spoiler" | "tg-time" | "tg-emoji" | "blockquote"
            ) {
                continue;
            }
            let token = cap.get(0).unwrap();
            let closing = &cap[1] == "/";
            // Ordinary span and blockquote tags can own their respective closing tags.
            let extension = match name {
                "span" => token.as_str() == r#"<span class="tg-spoiler">"#,
                "blockquote" => token
                    .as_str()
                    .strip_prefix("<blockquote")
                    .is_some_and(|s| s.trim_start() == "expandable>"),
                _ => true,
            };
            tags.push(Tag {
                range: pos.start.offset + token.start()..pos.start.offset + token.end(),
                name,
                closing,
                output: if closing || extension {
                    Output::Literal
                } else {
                    Output::Keep
                },
            });
        }
    } else if let Some(children) = node.children() {
        for child in children {
            collect_tags(child, source, tags);
        }
    }
}

pub(super) fn normalize(source: &str, strategy: UnsupportedTagsStrategy) -> Result<String> {
    let mut tags = Vec::new();
    collect_tags(&parse_gfm(source)?, source, &mut tags);
    let mut open: Vec<usize> = Vec::new();
    for index in 0..tags.len() {
        if !tags[index].closing {
            if !source[tags[index].range.clone()].ends_with("/>") {
                open.push(index);
            }
            continue;
        }
        let Some(&start) = open.last() else { continue };
        if tags[start].name != tags[index].name {
            continue;
        }
        open.pop();
        let (opening, closing) = match &source[tags[start].range.clone()] {
            "<u>" | "<ins>" => (Output::Marker(U_START), Output::Marker(U_END)),
            "<tg-spoiler>" | r#"<span class="tg-spoiler">"# => {
                (Output::Marker(SPOILER_MARK), Output::Marker(SPOILER_MARK))
            }
            _ => (Output::Keep, Output::Keep),
        };
        tags[start].output = opening;
        tags[index].output = closing;
    }

    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    for tag in tags {
        if matches!(tag.output, Output::Keep) {
            continue;
        }
        out.push_str(&source[last..tag.range.start]);
        match tag.output {
            Output::Marker(marker) => out.push_str(marker),
            Output::Literal if strategy != UnsupportedTagsStrategy::Remove => {
                // GFM decodes these escapes; the text renderer applies MarkdownV2 escaping.
                for ch in source[tag.range.clone()].chars() {
                    if ch.is_ascii_punctuation() {
                        out.push('\\');
                    }
                    out.push(ch);
                }
            }
            _ => {}
        }
        last = tag.range.end;
    }
    out.push_str(&source[last..]);
    Ok(out)
}
