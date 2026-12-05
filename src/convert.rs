use regex::Regex;
use std::sync::OnceLock;

use crate::definitions::collect_definitions;
use crate::errors::Result;
use crate::handlers::{RenderContext, Renderer};
use crate::types::{TextType, UnsupportedTagsStrategy};
use crate::utils::escape_symbols;

mod native;

const U_START: &str = "TGMDV2USTART";
const U_END: &str = "TGMDV2UEND";
// The leading < terminates bare URLs. Punctuation at both ends preserves emphasis.
const SPOILER_MARK: &str = "<:TGMDV2SPOILER:";
const EXPAND_FIRST: &str = "TGMDV2EXPFIRST ";
const EXPAND_END: &str = "<:TGMDV2EXPENDMARK";
const EXPAND_FIRST_LINE: &str = "> TGMDV2EXPFIRST ";

const UNDERLINE_PATTERN: &str = r"(?s)<(?:u|ins)>(.*?)</(?:u|ins)>";
const SPOILER_PATTERN: &str =
    r#"(?s)<(?:span class="tg-spoiler"|tg-spoiler)>(.*?)</(?:span|tg-spoiler)>"#;
const TG_EMOJI_PATTERN: &str = r#"(?s)<tg-emoji emoji-id="([^"]+)">(.*?)</tg-emoji>"#;
const TG_TIME_PATTERN: &str =
    r#"(?s)<tg-time unix="([^"]+)"(?: format="([^"]*)")?>(.*?)</tg-time>"#;
const EXPANDABLE_BLOCKQUOTE_PATTERN: &str = r"(?s)<blockquote\s+expandable>(.*?)</blockquote>";

static UNDERLINE_RE: OnceLock<Regex> = OnceLock::new();
static SPOILER_RE: OnceLock<Regex> = OnceLock::new();
static EXPANDABLE_BLOCKQUOTE_RE: OnceLock<Regex> = OnceLock::new();
static TG_EMOJI_RE: OnceLock<Regex> = OnceLock::new();
static TG_TIME_RE: OnceLock<Regex> = OnceLock::new();

fn underline_re() -> &'static Regex {
    UNDERLINE_RE.get_or_init(|| Regex::new(UNDERLINE_PATTERN).expect("invalid underline regex"))
}

fn spoiler_re() -> &'static Regex {
    SPOILER_RE.get_or_init(|| Regex::new(SPOILER_PATTERN).expect("invalid spoiler regex"))
}

fn expandable_blockquote_re() -> &'static Regex {
    EXPANDABLE_BLOCKQUOTE_RE.get_or_init(|| {
        Regex::new(EXPANDABLE_BLOCKQUOTE_PATTERN).expect("invalid expandable blockquote regex")
    })
}

fn tg_emoji_re() -> &'static Regex {
    TG_EMOJI_RE.get_or_init(|| Regex::new(TG_EMOJI_PATTERN).expect("invalid tg-emoji regex"))
}

fn tg_time_re() -> &'static Regex {
    TG_TIME_RE.get_or_init(|| Regex::new(TG_TIME_PATTERN).expect("invalid tg-time regex"))
}

fn tg_emoji_to_markdown(emoji_id: &str, label: &str) -> String {
    format!(
        "![{}](tg://emoji?id={emoji_id})",
        escape_symbols(label, TextType::MarkdownLabel)
    )
}

fn tg_time_to_markdown(unix: &str, format: Option<&str>, label: &str) -> String {
    let label = escape_symbols(label, TextType::MarkdownLabel);
    match format.filter(|value| !value.is_empty()) {
        Some(format) => format!("![{label}](tg://time?unix={unix}&format={format})"),
        None => format!("![{label}](tg://time?unix={unix})"),
    }
}

fn ends_with_blockquote_line(text: &str) -> bool {
    text.trim_end()
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with('>') && trimmed.len() > 1
        })
}

fn expandable_blockquote_to_markdown(content: &str, after_blockquote: bool) -> String {
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    if lines.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        let is_first = i == 0;
        let is_last = i + 1 == lines.len();

        out.push_str("> ");
        if is_first && after_blockquote {
            out.push_str(EXPAND_FIRST);
        }
        out.push_str(line);
        if is_last {
            out.push_str(EXPAND_END);
        }
        out.push('\n');
    }
    out
}

fn preprocess_expandable_blockquotes(text: &str) -> String {
    if !text.contains("<blockquote") {
        return text.to_owned();
    }

    let re = expandable_blockquote_re();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;

    for cap in re.captures_iter(text) {
        let m = cap
            .get(0)
            .expect("expandable blockquote match should exist");
        let before = &text[last..m.start()];
        out.push_str(before);

        let after_blockquote = ends_with_blockquote_line(before);
        if after_blockquote {
            let trimmed_before = before.trim_end();
            if !trimmed_before.is_empty() && !before.ends_with("\n\n") {
                if before.ends_with('\n') {
                    out.push('\n');
                } else {
                    out.push_str("\n\n");
                }
            }
        }

        let content = cap.get(1).map(|matched| matched.as_str()).unwrap_or("");
        out.push_str(&expandable_blockquote_to_markdown(
            content,
            after_blockquote,
        ));
        last = m.end();
    }

    out.push_str(&text[last..]);
    out
}

#[derive(Clone, Copy)]
struct Fence {
    marker: u8,
    len: usize,
}

fn fence_marker(line: &str) -> Option<Fence> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i] == b' ' && i < 3 {
        i += 1;
    }

    let marker = *bytes.get(i)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }

    let mut len = 0;
    while i + len < bytes.len() && bytes[i + len] == marker {
        len += 1;
    }

    (len >= 3).then_some(Fence { marker, len })
}

fn is_escaped(text: &str, offset: usize) -> bool {
    let backslashes = text.as_bytes()[..offset]
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count();
    backslashes % 2 == 1
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeSyntax {
    Gfm,
    Telegram,
}

fn transform_outside_inline_code<F>(input: &str, syntax: CodeSyntax, transform: &mut F) -> String
where
    F: FnMut(&str) -> String,
{
    if !input.as_bytes().contains(&b'`') {
        return transform(input);
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut plain_start = 0;

    while i < bytes.len() {
        if bytes[i] != b'`' || is_escaped(input, i) {
            i += 1;
            continue;
        }

        // Inline code can be delimited by N backticks and must close with the same N.
        let mut tick_len = 1;
        while i + tick_len < bytes.len() && bytes[i + tick_len] == b'`' {
            tick_len += 1;
        }

        let mut j = i + tick_len;
        let mut close_start: Option<usize> = None;
        while j < bytes.len() {
            if bytes[j] != b'`' || (syntax == CodeSyntax::Telegram && is_escaped(input, j)) {
                j += 1;
                continue;
            }

            let mut run_len = 1;
            while j + run_len < bytes.len() && bytes[j + run_len] == b'`' {
                run_len += 1;
            }

            if run_len == tick_len {
                close_start = Some(j);
                break;
            }

            j += run_len;
        }

        let Some(close_start) = close_start else {
            // Unclosed delimiter: treat it as plain text.
            i += tick_len;
            continue;
        };

        if plain_start < i {
            out.push_str(&transform(&input[plain_start..i]));
        }

        let end = close_start + tick_len;
        out.push_str(&input[i..end]);
        i = end;
        plain_start = i;
    }

    if plain_start < input.len() {
        out.push_str(&transform(&input[plain_start..]));
    }

    out
}

fn transform_outside_code<F>(input: &str, syntax: CodeSyntax, mut transform: F) -> String
where
    F: FnMut(&str) -> String,
{
    let mut out = String::with_capacity(input.len());
    let mut fence: Option<Fence> = None;
    let mut outside_buf = String::with_capacity(input.len());

    let flush_outside = |out: &mut String, buf: &mut String, transform: &mut F| {
        if !buf.is_empty() {
            out.push_str(&transform_outside_inline_code(buf, syntax, transform));
            buf.clear();
        }
    };

    for line in input.split_inclusive('\n') {
        if let Some(marker) = fence_marker(line) {
            match fence {
                None => {
                    flush_outside(&mut out, &mut outside_buf, &mut transform);
                    fence = Some(marker);
                    out.push_str(line);
                    continue;
                }
                Some(open) if open.marker == marker.marker && marker.len >= open.len => {
                    fence = None;
                    out.push_str(line);
                    continue;
                }
                Some(_) => {}
            }
        }

        if fence.is_some() {
            out.push_str(line);
        } else {
            outside_buf.push_str(line);
        }
    }

    flush_outside(&mut out, &mut outside_buf, &mut transform);
    out
}

fn preprocess_v2_html_tags(text: &str) -> String {
    transform_outside_code(text, CodeSyntax::Gfm, |chunk| {
        let chunk = preprocess_expandable_blockquotes(chunk);
        if !chunk.contains('<') {
            return chunk;
        }

        let with_emojis = tg_emoji_re().replace_all(&chunk, |caps: &regex::Captures| {
            tg_emoji_to_markdown(&caps[1], &caps[2])
        });
        let with_times =
            tg_time_re().replace_all(with_emojis.as_ref(), |caps: &regex::Captures| {
                tg_time_to_markdown(
                    &caps[1],
                    caps.get(2).map(|matched| matched.as_str()),
                    &caps[3],
                )
            });
        let with_underlines =
            underline_re().replace_all(with_times.as_ref(), format!("{U_START}${{1}}{U_END}"));
        spoiler_re()
            .replace_all(
                with_underlines.as_ref(),
                format!("{SPOILER_MARK}${{1}}{SPOILER_MARK}"),
            )
            .to_string()
    })
}

fn postprocess_v2_chunk(chunk: &str) -> String {
    if !chunk.contains(EXPAND_FIRST)
        && !chunk.contains(EXPAND_END)
        && !chunk.contains(U_START)
        && !chunk.contains(U_END)
        && !chunk.contains(SPOILER_MARK)
    {
        return chunk.to_owned();
    }

    let with_expandable = if chunk.contains(EXPAND_FIRST) || chunk.contains(EXPAND_END) {
        chunk
            .replace(EXPAND_FIRST_LINE, "**>")
            .replace(EXPAND_END, "||")
            .replace("\n\n**>", "\n**>")
    } else {
        chunk.to_owned()
    };
    let with_underlines = with_expandable.replace(U_START, "__").replace(U_END, "__");
    with_underlines.replace(SPOILER_MARK, "||")
}

fn finalize_v2_output(rendered: &str) -> String {
    transform_outside_code(rendered, CodeSyntax::Telegram, |chunk| {
        postprocess_v2_chunk(&chunk.replace("<!---->\n", ""))
    })
}

/// Converts a Markdown document into Telegram **MarkdownV2**.
///
/// This function renders the supported Markdown constructs and escapes Telegram MarkdownV2
/// reserved characters in plain text, so the output can be sent using Telegram's
/// `parse_mode = MarkdownV2`.
///
/// It is equivalent to calling [`convert_with_strategy`] with
/// [`UnsupportedTagsStrategy::Keep`].
///
/// The returned string ends with a trailing newline (`\n`) when the rendered output is
/// non-empty.
///
/// # Examples
///
/// ```rust
/// # fn main() -> telegram_markdown_v2::Result<()> {
/// use telegram_markdown_v2::convert;
///
/// let out = convert("Hello world!")?;
/// assert_eq!(out, "Hello world\\!\n");
/// # Ok(())
/// # }
/// ```
pub fn convert(markdown: &str) -> Result<String> {
    convert_with_strategy(markdown, UnsupportedTagsStrategy::Keep)
}

/// Converts a Markdown document into Telegram **MarkdownV2**, controlling how unsupported
/// constructs are handled.
///
/// Telegram MarkdownV2 does not support some Markdown/HTML constructs (for example:
/// tables and raw HTML blocks). When such nodes appear in the input, they
/// are handled according to `strategy`:
///
/// - [`UnsupportedTagsStrategy::Keep`]: keep the unsupported content as-is.
/// - [`UnsupportedTagsStrategy::Escape`]: escape the unsupported content as plain text.
/// - [`UnsupportedTagsStrategy::Remove`]: drop the unsupported content entirely.
///
/// All strategies recognize native spoilers (`||…||`) and expandable blockquotes
/// (a final unpaired `||` on the last quoted line, optionally introduced by `**>`).
/// The converter also recognizes the following HTML patterns
/// outside inline/fenced code and turns them into Telegram MarkdownV2 markers:
///
/// - `<u>…</u>` → `__…__` (underline)
/// - `<ins>…</ins>` → `__…__` (underline)
/// - `<span class="tg-spoiler">…</span>` / `<tg-spoiler>…</tg-spoiler>` → `||…||` (spoiler)
/// - `<tg-emoji emoji-id="…">…</tg-emoji>` → `![…](tg://emoji?id=…)` (custom emoji)
/// - `<tg-time unix="…" format="…">…</tg-time>` → `![…](tg://time?unix=…&format=…)` (date/time)
/// - `<blockquote expandable>…</blockquote>` → expandable blockquote (`> …||`)
///
/// # Examples
///
/// ```rust
/// # fn main() -> telegram_markdown_v2::Result<()> {
/// use telegram_markdown_v2::{UnsupportedTagsStrategy, convert_with_strategy};
///
/// let out = convert_with_strategy("<div>test</div>", UnsupportedTagsStrategy::Escape)?;
/// assert_eq!(out, "<div\\>test</div\\>\n");
/// # Ok(())
/// # }
/// ```
pub fn convert_with_strategy(markdown: &str, strategy: UnsupportedTagsStrategy) -> Result<String> {
    let processed_markdown = preprocess_v2_html_tags(markdown);
    let tree = native::parse(&processed_markdown)?;

    let definitions = collect_definitions(&tree);
    let context = RenderContext {
        definitions: &definitions,
        strategy,
    };

    let renderer = Renderer::new(&context);
    let result = renderer.render_root(&tree)?;
    Ok(finalize_v2_output(&result))
}
