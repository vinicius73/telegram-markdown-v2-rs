//! Locate Telegram delimiters in the source while respecting GFM inline and block scopes.
use std::collections::BTreeMap;
use std::ops::Range;

use markdown::mdast::Node;
use markdown::{ParseOptions, to_mdast};

use super::{EXPAND_END, EXPAND_FIRST_LINE, SPOILER_MARK, is_escaped};
use crate::errors::{Error, Result};

struct Edit {
    range: Range<usize>,
    replacement: &'static str,
}

// Keyed by the offset of the final ||. The optional offset identifies an explicit **> separator.
fn quote_ends(source: &str) -> BTreeMap<usize, Option<usize>> {
    let mut ends = BTreeMap::new();
    let mut lines = source.split_inclusive('\n').peekable();
    let mut offset = 0;
    let mut separator = None;
    while let Some(line) = lines.next() {
        let start = offset;
        offset += line.len();
        if line.starts_with("**>") {
            separator = Some(start);
        } else if !line.starts_with('>') {
            separator = None;
            continue;
        }
        let trimmed = line.trim_end();
        if !lines.peek().is_some_and(|next| next.starts_with('>')) {
            if trimmed.ends_with("||") {
                ends.insert(start + trimmed.len() - 2, separator);
            }
            separator = None;
        }
    }
    ends
}

// A separator can be plain text or one of the stars that GFM assigned to emphasis.
// Descend by source position so literal code, link destinations and tables stay opaque.
fn inline_markup_at(node: &Node, offset: usize) -> bool {
    if matches!(node, Node::Table(_)) {
        return false;
    }
    if let Some(children) = node.children() {
        let index =
            children.partition_point(|child| child.position().unwrap().end.offset <= offset);
        if let Some(child) = children
            .get(index)
            .filter(|child| child.position().unwrap().start.offset <= offset)
        {
            return inline_markup_at(child, offset);
        }
    }
    matches!(
        node,
        Node::Text(_) | Node::Strong(_) | Node::Emphasis(_) | Node::Delete(_)
    )
}

struct Delimiters<'a> {
    source: &'a str,
    quote_ends: BTreeMap<usize, Option<usize>>,
    edits: Vec<Edit>,
}

impl Delimiters<'_> {
    fn visit(&mut self, node: &Node, in_quote: bool) {
        // Tables have their own pipe grammar. Only explicit links have a separate label.
        if matches!(node, Node::Table(_)) {
            return;
        }
        let Some(children) = node.children() else {
            return;
        };
        let mut open = None;
        for child in children {
            match child {
                Node::Text(text) => {
                    let pos = text.position.as_ref().expect("parsed text has a position");
                    self.scan_text(pos.start.offset..pos.end.offset, &mut open, in_quote);
                }
                Node::Link(link) => {
                    let pos = link.position.as_ref().expect("parsed link has a position");
                    // GFM includes trailing pipes in bare URLs. A surrounding spoiler or
                    // expandable quote can claim that suffix without changing pipes in the URL.
                    let end = pos.end.offset;
                    let raw = &self.source[pos.start.offset..end];
                    if raw.starts_with('[') {
                        self.visit(child, in_quote);
                    } else if raw.ends_with("||")
                        && (open.is_some() || in_quote && self.quote_ends.contains_key(&(end - 2)))
                    {
                        let start = pos.start.offset + raw.trim_end_matches('|').len();
                        self.scan_text(start..end, &mut open, in_quote);
                    }
                }
                Node::InlineCode(_) | Node::Code(_) => open = None,
                _ => self.visit(child, in_quote || matches!(child, Node::Blockquote(_))),
            }
        }
    }

    fn scan_text(&mut self, range: Range<usize>, open: &mut Option<usize>, in_quote: bool) {
        let mut cursor = range.start;
        while let Some(index) = self.source[cursor..range.end].find("||") {
            let at = cursor + index;
            if is_escaped(self.source, at) {
                cursor = at + 1;
                continue;
            }
            cursor = at + 2;
            if let Some(start) = open.take() {
                if start + 2 < at {
                    for offset in [start, at] {
                        self.edits.push(Edit {
                            range: offset..offset + 2,
                            replacement: SPOILER_MARK,
                        });
                    }
                }
            } else if in_quote && self.quote_ends.contains_key(&at) {
                self.edits.push(Edit {
                    range: at..cursor,
                    replacement: EXPAND_END,
                });
                // An unquoted line would otherwise become a GFM lazy continuation.
                if let Some((_, next)) = self.source[cursor..]
                    .split_once('\n')
                    .filter(|(_, next)| !next.is_empty() && !next.starts_with(['\n', '\r']))
                {
                    let end = self.source.len() - next.len();
                    self.edits.push(Edit {
                        range: end..end,
                        replacement: "\n",
                    });
                }
            } else {
                *open = Some(at);
            }
        }
    }
}

fn apply_edits(source: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_unstable_by_key(|edit| (edit.range.start, edit.range.end));
    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    for edit in edits {
        out.push_str(&source[last..edit.range.start]);
        out.push_str(edit.replacement);
        last = edit.range.end;
    }
    out.push_str(&source[last..]);
    out
}

/// Use GFM source positions to recognize native syntax only where Markdown allows text.
pub(super) fn parse(source: &str) -> Result<Node> {
    let parse_gfm = |source: &str| {
        to_mdast(source, &ParseOptions::gfm()).map_err(|message| Error::MarkdownParse { message })
    };
    let mut tree = parse_gfm(source)?;
    if !source.contains("||") {
        return Ok(tree);
    }

    let mut ends = quote_ends(source);
    let mut separators = Vec::new();
    for (&end, &start) in &ends {
        let Some(start) = start else { continue };
        if !is_escaped(source, end)
            && inline_markup_at(&tree, start)
            && inline_markup_at(&tree, end)
        {
            let prefix_end = start + 3;
            let space = usize::from(source[prefix_end..].starts_with(' '));
            separators.push(Edit {
                range: start..start,
                replacement: "\n\n",
            });
            separators.push(Edit {
                range: start..prefix_end + space,
                replacement: EXPAND_FIRST_LINE,
            });
        }
    }
    // Establish the block boundary before matching inline pairs inside the new quote.
    let quoted;
    let source = if separators.is_empty() {
        source
    } else {
        quoted = apply_edits(source, separators);
        tree = parse_gfm(&quoted)?;
        ends = quote_ends(&quoted);
        &quoted
    };

    let mut delimiters = Delimiters {
        source,
        quote_ends: ends,
        edits: Vec::new(),
    };
    delimiters.visit(&tree, false);
    if delimiters.edits.is_empty() {
        Ok(tree)
    } else {
        parse_gfm(&apply_edits(source, delimiters.edits))
    }
}
