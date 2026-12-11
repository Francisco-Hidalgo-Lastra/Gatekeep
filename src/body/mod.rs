//! Formatted email bodies: blocks of styled text with inline links, and
//! images, built from an HTML part (see [`html`]) or a plain-text part, for
//! the reading pane.

mod html;

use serde::{Deserialize, Serialize};

pub use html::from_html;

/// Span style bits.
pub const BOLD: u8 = 1;
pub const ITALIC: u8 = 1 << 1;
pub const UNDERLINE: u8 = 1 << 2;
pub const STRIKE: u8 = 1 << 3;
pub const MONO: u8 = 1 << 4;
pub const MUTED: u8 = 1 << 5;

/// Gap left by one blank line between blocks, in points.
pub const BLANK_LINE: f32 = 18.0;

/// Version of the converter output. Cached bodies with an older version are
/// downloaded and converted again.
pub const FORMAT: u8 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RichBody {
    pub blocks: Vec<Block>,
    #[serde(rename = "v", default)]
    pub format: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockKind {
    #[default]
    Text,
    /// Preformatted text: whitespace kept, monospace.
    Pre,
    /// A lone link styled as a button by the sender.
    Button,
    /// Horizontal rule.
    Rule,
    /// One or more images side by side, wrapping onto more rows if needed.
    Images,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    #[serde(rename = "k", default, skip_serializing_if = "is_default")]
    pub kind: BlockKind,
    #[serde(rename = "s", default, skip_serializing_if = "Vec::is_empty")]
    pub spans: Vec<Span>,
    /// Vertical space above the block, in points.
    #[serde(rename = "g", default, skip_serializing_if = "is_default")]
    pub gap: u8,
    /// Blockquote nesting depth.
    #[serde(rename = "q", default, skip_serializing_if = "is_default")]
    pub quote: u8,
    /// List nesting depth.
    #[serde(rename = "i", default, skip_serializing_if = "is_default")]
    pub indent: u8,
    /// List item marker, such as "•" or "3.".
    #[serde(rename = "m", default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(rename = "c", default, skip_serializing_if = "is_default")]
    pub center: bool,
    /// The images of an [`BlockKind::Images`] block.
    #[serde(rename = "p", default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Picture>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    /// An `http` or `https` URL.
    #[serde(rename = "u")]
    pub src: String,
    #[serde(rename = "a", default, skip_serializing_if = "String::is_empty")]
    pub alt: String,
    /// Width set by the sender in points; 0 when unset.
    #[serde(rename = "w", default, skip_serializing_if = "is_default")]
    pub width: u16,
    /// Width set by the sender as a percentage of the email's width; 0 when unset.
    #[serde(rename = "pc", default, skip_serializing_if = "is_default")]
    pub percent: u8,
    /// Height set by the sender in points; 0 when unset.
    #[serde(rename = "h", default, skip_serializing_if = "is_default")]
    pub height: u16,
    #[serde(rename = "l", default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    #[serde(rename = "t")]
    pub text: String,
    /// [`BOLD`], [`ITALIC`] and the other style bits.
    #[serde(rename = "f", default, skip_serializing_if = "is_default")]
    pub style: u8,
    /// Font size in points; 0 means the default body size.
    #[serde(rename = "z", default, skip_serializing_if = "is_default")]
    pub size: u8,
    #[serde(rename = "l", default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl Block {
    /// The block's text; for images, their alt text.
    pub fn text(&self) -> String {
        if self.kind == BlockKind::Images {
            let alts: Vec<&str> = self.images.iter().map(|p| p.alt.as_str()).filter(|a| !a.is_empty()).collect();
            return alts.join(" ");
        }
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

/// Append text to `spans`, merging it into the last span when the styles match.
pub(crate) fn push_span(spans: &mut Vec<Span>, text: &str, style: u8, size: u8, link: Option<&str>) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
        && last.size == size
        && last.link.as_deref() == link
    {
        last.text.push_str(text);
        return;
    }
    spans.push(Span { text: text.to_owned(), style, size, link: link.map(str::to_owned) });
}

impl RichBody {
    /// Lay out a text/plain body the way webmail shows one: line breaks kept,
    /// blank lines as vertical space, `>` quotes indented, and URLs and email
    /// addresses turned into links.
    pub fn from_plain(text: &str) -> Self {
        fn close(blocks: &mut Vec<Block>, lines: &mut Vec<&str>, gap: f32, quote: u8) {
            if !lines.is_empty() {
                blocks.push(Block { spans: linkify(&lines.join("\n"), 0), gap: gap as u8, quote, ..Block::default() });
                lines.clear();
            }
        }

        let text = text.replace("\r\n", "\n");
        let mut blocks: Vec<Block> = Vec::new();
        let mut lines: Vec<&str> = Vec::new();
        let (mut gap, mut depth, mut blank) = (0.0, 0u8, 0u32);
        for raw in text.lines() {
            let (d, line) = strip_quote(raw);
            let line = line.trim_end();
            if line.is_empty() {
                close(&mut blocks, &mut lines, gap, depth);
                blank += 1;
                continue;
            }
            if d != depth {
                close(&mut blocks, &mut lines, gap, depth);
            }
            if lines.is_empty() {
                gap = match (blocks.is_empty(), blank) {
                    (true, _) => 0.0,
                    (false, 0) => 4.0,
                    (false, n) => BLANK_LINE * n.min(2) as f32,
                };
                depth = d;
                blank = 0;
            }
            lines.push(line);
        }
        close(&mut blocks, &mut lines, gap, depth);
        Self { blocks, format: FORMAT }
    }

    /// Readable plain text for rules, AI prompts and snippets. With
    /// `with_links`, link targets that differ from their text are listed at the end.
    pub fn plain_text(&self, with_links: bool) -> String {
        let mut out = String::new();
        let mut links: Vec<&str> = Vec::new();
        for (i, block) in self.blocks.iter().enumerate() {
            if i > 0 {
                out.push('\n');
                if block.gap >= 8 {
                    out.push('\n');
                }
            }
            let span_links = block.spans.iter().filter_map(|s| Some((s.link.as_deref()?, s.text.trim())));
            let image_links = block.images.iter().filter_map(|p| Some((p.link.as_deref()?, "")));
            for (link, text) in span_links.chain(image_links) {
                if link != text && !link.starts_with("mailto:") && !links.contains(&link) {
                    links.push(link);
                }
            }
            let text = match block.kind {
                BlockKind::Rule => "---".to_owned(),
                _ => block.text(),
            };
            let quote = "> ".repeat(block.quote as usize);
            let indent = "  ".repeat(block.indent.saturating_sub(1) as usize);
            for (j, line) in text.split('\n').enumerate() {
                if j > 0 {
                    out.push('\n');
                }
                out.push_str(&quote);
                out.push_str(&indent);
                match (&block.marker, j) {
                    (Some(m), 0) => {
                        out.push_str(m);
                        out.push(' ');
                    }
                    (Some(m), _) => out.push_str(&" ".repeat(m.chars().count() + 1)),
                    (None, _) => {}
                }
                out.push_str(line);
            }
        }
        if with_links && !links.is_empty() {
            out.push_str("\n\nLinks:");
            for link in links {
                out.push('\n');
                out.push_str(link);
            }
        }
        out
    }
}

/// Split the `>` quote markers off a plain-text line.
fn strip_quote(line: &str) -> (u8, &str) {
    let mut depth = 0u8;
    let mut rest = line;
    while let Some(r) = rest.trim_start_matches(' ').strip_prefix('>') {
        depth = depth.saturating_add(1);
        rest = r;
    }
    if depth > 0 {
        rest = rest.strip_prefix(' ').unwrap_or(rest);
    }
    (depth, rest)
}

/// Split text into spans, turning URLs and email addresses into links.
pub(crate) fn linkify(text: &str, style: u8) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut plain_start = 0;
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let Some(ws) = rest.find(|ch: char| !ch.is_whitespace()) else { break };
        let start = pos + ws;
        let end = text[start..]
            .find(char::is_whitespace)
            .map_or(text.len(), |e| start + e);
        if let Some((a, b, target)) = link_in_word(&text[start..end]) {
            push_span(&mut spans, &text[plain_start..start + a], style, 0, None);
            push_span(&mut spans, &text[start + a..start + b], style | UNDERLINE, 0, Some(&target));
            plain_start = start + b;
        }
        pos = end;
    }
    push_span(&mut spans, &text[plain_start..], style, 0, None);
    spans
}

/// Byte range and target of a link inside one whitespace-free word.
fn link_in_word(word: &str) -> Option<(usize, usize, String)> {
    let lead = word.len() - word.trim_start_matches(['<', '(', '[', '"', '\'']).len();
    let mut core = &word[lead..];
    loop {
        let trimmed = core.trim_end_matches(['.', ',', ';', ':', '!', '?', '>', ']', '"', '\'', '*']);
        let trimmed = match trimmed.strip_suffix(')') {
            Some(t) if trimmed.matches('(').count() < trimmed.matches(')').count() => t,
            _ => trimmed,
        };
        if trimmed.len() == core.len() {
            break;
        }
        core = trimmed;
    }
    let lower = core.to_ascii_lowercase();
    let target = if (lower.starts_with("https://") || lower.starts_with("http://")) && core.len() > 8 {
        core.to_owned()
    } else if lower.starts_with("www.") && core[4..].contains('.') {
        format!("https://{core}")
    } else if lower.starts_with("mailto:") && core.contains('@') {
        core.to_owned()
    } else if is_email(core) {
        format!("mailto:{core}")
    } else {
        return None;
    };
    Some((lead, lead + core.len(), target))
}

fn is_email(s: &str) -> bool {
    let Some((user, domain)) = s.split_once('@') else { return false };
    !user.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && user.chars().all(|c| c.is_alphanumeric() || "._%+-".contains(c))
        && domain.chars().all(|c| c.is_alphanumeric() || ".-".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(body: &RichBody) -> Vec<String> {
        body.blocks.iter().map(Block::text).collect()
    }

    #[test]
    fn plain_paragraphs_keep_line_breaks() {
        let b = RichBody::from_plain("Hi Sam,\r\n\r\nLine one\nLine two\n\n\n\nBye");
        assert_eq!(texts(&b), ["Hi Sam,", "Line one\nLine two", "Bye"]);
        assert_eq!(b.blocks[0].gap, 0);
        assert_eq!(b.blocks[1].gap, BLANK_LINE as u8);
        assert_eq!(b.blocks[2].gap, (BLANK_LINE * 2.0) as u8);
    }

    #[test]
    fn plain_quotes_get_depth() {
        let b = RichBody::from_plain("Sure.\n\nOn Monday Jo wrote:\n> Lunch?\n> > Earlier\nThanks");
        assert_eq!(texts(&b), ["Sure.", "On Monday Jo wrote:", "Lunch?", "Earlier", "Thanks"]);
        let depths: Vec<u8> = b.blocks.iter().map(|b| b.quote).collect();
        assert_eq!(depths, [0, 0, 1, 2, 0]);
    }

    #[test]
    fn links_are_detected() {
        let spans = linkify("See (https://example.com/a_(b)) or www.test.org, mail me@x.io.", 0);
        let links: Vec<(&str, &str)> = spans
            .iter()
            .filter_map(|s| Some((s.text.as_str(), s.link.as_deref()?)))
            .collect();
        assert_eq!(
            links,
            [
                ("https://example.com/a_(b)", "https://example.com/a_(b)"),
                ("www.test.org", "https://www.test.org"),
                ("me@x.io", "mailto:me@x.io"),
            ]
        );
        let all: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(all, "See (https://example.com/a_(b)) or www.test.org, mail me@x.io.");
    }
}
