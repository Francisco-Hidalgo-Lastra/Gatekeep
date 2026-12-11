//! Convert an HTML email part into a [`RichBody`].
//!
//! Email HTML is mostly nested layout tables with inline styles. This walks the
//! DOM and keeps what affects reading: paragraphs and line breaks, headings and
//! font sizes, bold/italic/underline, links, lists, quotes, centered text and
//! button-styled links. Content the sender hides (preheaders, spacers) is left
//! out of the body and returned separately for the inbox snippet. Colors and
//! fonts are dropped so every email reads in the app's theme. Images keep
//! their URL, size and link; tracking pixels are dropped.

use std::rc::Rc;

use html5ever::tendril::TendrilSink;
use html5ever::{Attribute, ParseOpts, parse_document};
use markup5ever_rcdom::{Handle, NodeData, RcDom};

use super::{
    BLANK_LINE, BOLD, Block, BlockKind, FORMAT, ITALIC, MONO, MUTED, Picture, RichBody, STRIKE, Span, UNDERLINE,
    push_span,
};

/// Font size emails assume when they don't set one, for `em` and `%` sizes.
const DEFAULT_PX: f32 = 16.0;
/// Most space kept between blocks, in points.
const MAX_GAP: f32 = 2.0 * BLANK_LINE;
const MAX_DEPTH: usize = 200;
const MAX_HIDDEN: usize = 300;
/// Cells of one table row this short are joined onto one line.
const MAX_ROW_CHARS: usize = 100;
const MAX_BUTTON_CHARS: usize = 60;

/// The body, and the text the sender hid (usually the inbox preview line).
pub fn from_html(html: &str) -> (RichBody, String) {
    let dom = parse_document(RcDom::default(), ParseOpts::default()).one(html);
    let mut b = Builder::default();
    b.walk(&dom.document, &Ctx::default(), 0);
    b.flush();
    (RichBody { blocks: b.blocks, format: FORMAT }, b.hidden.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Inherited formatting while walking the DOM.
#[derive(Clone, Default)]
struct Ctx {
    style: u8,
    /// Font size in px; 0 means the default.
    size: f32,
    center: bool,
    link: Option<Rc<str>>,
    /// The link has its own background color, so it is drawn as a button.
    button: bool,
    /// The nearest cell or container has a non-white background.
    colored_bg: bool,
    pre: bool,
    hidden: bool,
    /// `font-size: 0`, used to swallow whitespace between layout cells.
    zero_font: bool,
}

/// Layout of the block being filled, fixed when its first text arrives.
struct Start {
    kind: BlockKind,
    quote: u8,
    indent: u8,
    center: bool,
    marker: Option<String>,
}

#[derive(Default)]
struct Builder {
    blocks: Vec<Block>,
    spans: Vec<Span>,
    /// Images of the current block. A block holds either text or images.
    images: Vec<Picture>,
    start: Option<Start>,
    /// Every span of the current block is part of a button-styled link.
    button: bool,
    /// Collapsed whitespace waiting for the next visible text.
    space: bool,
    quote: u8,
    indent: u8,
    marker: Option<String>,
    /// Margin owed before the next block, in points.
    margin: f32,
    /// Blank lines owed before the next block.
    blank: u32,
    hidden: String,
}

impl Builder {
    fn walk(&mut self, node: &Handle, ctx: &Ctx, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match &node.data {
            NodeData::Document => self.children(node, ctx, depth),
            NodeData::Text { contents } => self.text(&contents.borrow(), ctx),
            NodeData::Element { name, attrs, .. } => {
                let attrs = attrs.borrow();
                self.element(node, &name.local, &attrs, ctx, depth);
            }
            _ => {}
        }
    }

    fn children(&mut self, node: &Handle, ctx: &Ctx, depth: usize) {
        for child in node.children.borrow().iter() {
            self.walk(child, ctx, depth + 1);
        }
    }

    fn element(&mut self, node: &Handle, tag: &str, attrs: &[Attribute], parent: &Ctx, depth: usize) {
        if SKIPPED.contains(&tag) {
            return;
        }
        let css = Css::parse(attr(attrs, "style").unwrap_or_default());
        let mut ctx = parent.clone();
        if is_hidden(attrs, &css) {
            ctx.hidden = true;
        }
        match tag {
            "br" => return self.line_break(&ctx),
            "img" => {
                if !ctx.hidden {
                    self.image(attrs, &css, &mut ctx);
                }
                return;
            }
            "hr" => {
                if !ctx.hidden {
                    self.flush();
                    self.add_margin(8.0);
                    self.push_block(Block { kind: BlockKind::Rule, ..Block::default() });
                    self.add_margin(8.0);
                }
                return;
            }
            _ => {}
        }
        self.apply_tag(tag, attrs, &mut ctx);
        self.apply_css(&css, &mut ctx);
        if tag == "a" {
            ctx.button = ctx.link.is_some()
                && (css.get("background-color").or_else(|| css.get("background")).is_some_and(is_colored)
                    || parent.colored_bg);
        }

        if !BLOCKS.contains(&tag) {
            return self.children(node, &ctx, depth);
        }

        // Block element: own line(s), with margins around it.
        self.flush();
        let (top, bottom) = margins(tag, &css);
        self.add_margin(top);
        let produced = self.blocks.len();
        let (quote, indent) = (self.quote, self.indent);
        match tag {
            "blockquote" => self.quote = self.quote.saturating_add(1),
            "ul" | "ol" | "dd" => self.indent = self.indent.saturating_add(1),
            _ => {}
        }

        match tag {
            "ul" | "ol" => self.list(node, tag == "ol", attrs, &ctx, depth),
            "tr" => self.row(node, &ctx, depth),
            _ => self.children(node, &ctx, depth),
        }

        self.flush();
        self.quote = quote;
        self.indent = indent;
        if self.blocks.len() == produced
            && let Some(h) = attr(attrs, "height").or_else(|| css.get("height")).and_then(length)
        {
            // Empty spacer cell or div.
            self.add_margin(h);
        }
        self.add_margin(bottom);
    }

    fn image(&mut self, attrs: &[Attribute], css: &Css, ctx: &mut Ctx) {
        // The style attribute overrides the width and height attributes.
        let dim = |name: &str| css.get(name).or_else(|| attr(attrs, name)).map(str::trim);
        let width = dim("width");
        let height = dim("height").and_then(length);
        let percent = width.and_then(|w| w.strip_suffix('%')).and_then(|p| p.trim().parse::<f32>().ok());
        let width = width.and_then(length);
        if width.is_some_and(|w| w <= 2.0) || height.is_some_and(|h| h <= 2.0) {
            return; // Tracking pixel or spacer.
        }
        let alt = attr(attrs, "alt").map(str::trim).unwrap_or_default();
        let src = attr(attrs, "src").map(str::trim).unwrap_or_default();
        let lower = src.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            // Inline attachments (`cid:`) and data URLs aren't loaded; show the alt text.
            if !alt.is_empty() {
                ctx.style |= MUTED;
                self.text(&format!(" {alt} "), ctx);
            }
            return;
        }
        if !self.spans.is_empty() {
            self.flush();
        }
        self.begin(ctx);
        let to_u16 = |v: f32| v.round().clamp(0.0, f32::from(u16::MAX)) as u16;
        self.images.push(Picture {
            src: src.to_owned(),
            alt: alt.to_owned(),
            width: width.map_or(0, to_u16),
            percent: percent.map_or(0, |p| p.round().clamp(1.0, 100.0) as u8),
            height: height.map_or(0, to_u16),
            link: ctx.link.as_deref().map(str::to_owned),
        });
    }

    /// Formatting implied by the tag and its presentational attributes.
    fn apply_tag(&mut self, tag: &str, attrs: &[Attribute], ctx: &mut Ctx) {
        match tag {
            "b" | "strong" | "th" => ctx.style |= BOLD,
            "i" | "em" | "cite" | "var" | "dfn" => ctx.style |= ITALIC,
            "u" | "ins" => ctx.style |= UNDERLINE,
            "s" | "strike" | "del" => ctx.style |= STRIKE,
            "code" | "tt" | "kbd" | "samp" => ctx.style |= MONO,
            "pre" => {
                ctx.style |= MONO;
                ctx.pre = true;
            }
            "center" => ctx.center = true,
            // A wrapper cell centers a wide layout table, not the text inside it,
            // as email HTML usually renders in quirks mode where tables don't
            // inherit alignment. A narrow table, like a row of links, stays centered.
            "table" if attr(attrs, "width").is_some_and(is_wide) => ctx.center = false,
            "big" => ctx.size = current_px(ctx) * 1.2,
            "small" => ctx.size = current_px(ctx) * 0.85,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                ctx.style |= BOLD;
                ctx.size = [24.0, 20.0, 17.0, 15.0, 14.0, 13.0][(tag.as_bytes()[1] - b'1') as usize];
            }
            "font" => {
                if let Some(px) = attr(attrs, "size").and_then(font_tag_size) {
                    ctx.size = px;
                }
                if let Some(c) = attr(attrs, "color") {
                    set_color(ctx, c);
                }
            }
            "a" => {
                if let Some(href) = attr(attrs, "href").map(str::trim)
                    && is_safe_link(href)
                {
                    ctx.link = Some(Rc::from(href));
                    ctx.style |= UNDERLINE;
                }
            }
            _ => {}
        }
        if let Some(align) = attr(attrs, "align")
            && tag != "table"
            && tag != "img"
        {
            ctx.center = align.eq_ignore_ascii_case("center");
        }
        if let Some(bg) = attr(attrs, "bgcolor") {
            ctx.colored_bg = is_colored(bg);
        }
    }

    /// Formatting from the inline `style` attribute.
    fn apply_css(&mut self, css: &Css, ctx: &mut Ctx) {
        if let Some(w) = css.get("font-weight") {
            match w {
                "bold" | "bolder" | "600" | "700" | "800" | "900" => ctx.style |= BOLD,
                "normal" | "lighter" | "100" | "200" | "300" | "400" => ctx.style &= !BOLD,
                _ => {}
            }
        }
        if let Some(s) = css.get("font-style") {
            if s.starts_with("italic") || s.starts_with("oblique") {
                ctx.style |= ITALIC;
            } else if s == "normal" {
                ctx.style &= !ITALIC;
            }
        }
        if let Some(d) = css.get("text-decoration").or_else(|| css.get("text-decoration-line")) {
            if d.contains("none") {
                ctx.style &= !(UNDERLINE | STRIKE);
            }
            if d.contains("underline") {
                ctx.style |= UNDERLINE;
            }
            if d.contains("line-through") {
                ctx.style |= STRIKE;
            }
        }
        if let Some(px) = css.get("font-size").and_then(|v| css_font_size(v, current_px(ctx))) {
            ctx.zero_font = px < 1.0;
            ctx.size = px;
        }
        if let Some(a) = css.get("text-align") {
            ctx.center = a == "center";
        }
        if let Some(c) = css.get("color") {
            set_color(ctx, c);
        }
        if let Some(bg) = css.get("background-color").or_else(|| css.get("background")) {
            ctx.colored_bg = is_colored(bg);
        }
        if css.get("font-family").is_some_and(|f| f.contains("monospace") || f.contains("courier")) {
            ctx.style |= MONO;
        }
    }

    fn list(&mut self, node: &Handle, ordered: bool, attrs: &[Attribute], ctx: &Ctx, depth: usize) {
        let mut n: i64 = attr(attrs, "start").and_then(|s| s.trim().parse().ok()).unwrap_or(1);
        for child in node.children.borrow().iter() {
            let is_item = matches!(&child.data, NodeData::Element { name, .. } if &*name.local == "li");
            if is_item {
                self.flush();
                self.add_margin(2.0);
                self.marker = Some(if ordered { format!("{n}.") } else { "•".to_owned() });
                n += 1;
            }
            self.walk(child, ctx, depth + 1);
            if is_item {
                self.flush();
                self.marker = None;
            }
        }
    }

    /// Walk a table row. When each cell holds one short line, put the cells on
    /// one line, like the row reads on screen.
    fn row(&mut self, node: &Handle, ctx: &Ctx, depth: usize) {
        let first = self.blocks.len();
        let mut joinable = true;
        for child in node.children.borrow().iter() {
            let before = self.blocks.len();
            self.walk(child, ctx, depth + 1);
            self.flush();
            if self.blocks.len() - before > 1 {
                joinable = false;
            }
        }
        let cells = &self.blocks[first..];
        if !joinable || cells.len() < 2 {
            return;
        }
        let image_row = cells.iter().all(|b| {
            b.kind == BlockKind::Images && b.marker.is_none() && b.quote == cells[0].quote && b.indent == cells[0].indent
        });
        if image_row {
            let rest: Vec<Block> = self.blocks.drain(first + 1..).collect();
            self.blocks[first].images.extend(rest.into_iter().flat_map(|b| b.images));
            return;
        }
        let same_layout = cells.iter().all(|b| {
            b.kind == BlockKind::Text && b.marker.is_none() && b.quote == cells[0].quote && b.indent == cells[0].indent
        });
        let chars: usize = cells.iter().flat_map(|b| &b.spans).map(|s| s.text.chars().count()).sum();
        let multiline = cells.iter().flat_map(|b| &b.spans).any(|s| s.text.contains('\n'));
        if !same_layout || multiline || chars > MAX_ROW_CHARS {
            return;
        }
        let rest: Vec<Block> = self.blocks.drain(first + 1..).collect();
        let joined = &mut self.blocks[first];
        for cell in rest {
            push_span(&mut joined.spans, "   ", 0, 0, None);
            for s in cell.spans {
                push_span(&mut joined.spans, &s.text, s.style, s.size, s.link.as_deref());
            }
        }
    }

    fn text(&mut self, s: &str, ctx: &Ctx) {
        if ctx.zero_font {
            return;
        }
        if ctx.hidden {
            if self.hidden.len() < MAX_HIDDEN {
                self.hidden.extend(s.chars().filter(|c| !is_invisible(*c)));
                self.hidden.push(' ');
            }
            return;
        }
        if ctx.pre {
            let text: String = s.chars().filter(|c| *c != '\r').collect::<String>().replace('\t', "    ");
            if !text.is_empty() {
                if !self.images.is_empty() {
                    self.flush();
                }
                self.begin(ctx);
                self.push(&text.replace('\u{a0}', " "), ctx);
            }
            return;
        }
        let mut run = String::new();
        for ch in s.chars() {
            if is_invisible(ch) {
                continue;
            }
            if ch.is_ascii_whitespace() || ch == '\u{2007}' {
                self.emit(&mut run, ctx);
                if self.spans.last().is_some_and(|s| !s.text.ends_with('\n')) {
                    self.space = true;
                }
                continue;
            }
            run.push(if ch == '\u{a0}' { ' ' } else { ch });
        }
        self.emit(&mut run, ctx);
    }

    /// Append a run of visible text, preceded by any pending collapsed space.
    fn emit(&mut self, run: &mut String, ctx: &Ctx) {
        if run.is_empty() {
            return;
        }
        if !self.images.is_empty() {
            self.flush();
        }
        self.begin(ctx);
        if std::mem::take(&mut self.space)
            && let Some(prev) = self.spans.last()
        {
            // The space takes the style of the text before it. It keeps a link
            // or underline only when the text after it continues that link or underline.
            const LINES: u8 = UNDERLINE | STRIKE;
            let same_link = prev.link.as_deref() == ctx.link.as_deref();
            let lines = if same_link { prev.style & ctx.style & LINES } else { 0 };
            let style = (prev.style & !LINES) | lines;
            let link = if same_link { prev.link.clone() } else { None };
            let size = prev.size;
            push_span(&mut self.spans, " ", style, size, link.as_deref());
        }
        self.push(run, ctx);
        run.clear();
    }

    fn push(&mut self, text: &str, ctx: &Ctx) {
        if !(ctx.button && ctx.link.is_some()) && !text.trim().is_empty() {
            self.button = false;
        }
        push_span(&mut self.spans, text, ctx.style, size_of(ctx), ctx.link.as_deref());
    }

    /// Fix the layout of the current block when its first text arrives.
    fn begin(&mut self, ctx: &Ctx) {
        if self.start.is_none() {
            self.start = Some(Start {
                kind: if ctx.pre { BlockKind::Pre } else { BlockKind::Text },
                quote: self.quote,
                indent: self.indent,
                center: ctx.center,
                marker: self.marker.take(),
            });
            self.button = true;
        }
    }

    fn line_break(&mut self, ctx: &Ctx) {
        if ctx.hidden || ctx.zero_font {
            return;
        }
        if !self.images.is_empty() {
            // Ends the line of images.
            self.flush();
            return;
        }
        if self.spans.is_empty() {
            self.blank += 1;
        } else {
            push_span(&mut self.spans, "\n", 0, 0, None);
        }
        self.space = false;
    }

    fn add_margin(&mut self, m: f32) {
        self.margin = self.margin.max(m);
    }

    /// Close the current block.
    fn flush(&mut self) {
        self.space = false;
        let Some(start) = self.start.take() else {
            self.spans.clear();
            self.images.clear();
            return;
        };
        if !self.images.is_empty() {
            self.spans.clear();
            let images = std::mem::take(&mut self.images);
            self.push_block(Block {
                kind: BlockKind::Images,
                images,
                quote: start.quote,
                indent: start.indent,
                center: start.center,
                marker: start.marker,
                ..Block::default()
            });
            return;
        }
        let mut spans = std::mem::take(&mut self.spans);
        // A trailing <br> ends the line; each further one leaves a blank line.
        let mut breaks = 0;
        while let Some(last) = spans.last_mut() {
            let kept = last.text.trim_end_matches(['\n', ' ']).len();
            breaks += last.text[kept..].matches('\n').count() as u32;
            last.text.truncate(kept);
            if !last.text.is_empty() {
                break;
            }
            spans.pop();
        }
        if spans.iter().all(|s| s.text.trim().is_empty()) {
            // A paragraph of &nbsp; is a spacer line.
            if start.marker.is_some() {
                self.marker = start.marker;
            }
            self.blank += 1;
            return;
        }
        let text_len: usize = spans.iter().map(|s| s.text.chars().count()).sum();
        let multiline = spans.iter().any(|s| s.text.contains('\n'));
        let kind = if self.button && start.kind == BlockKind::Text && text_len <= MAX_BUTTON_CHARS && !multiline {
            BlockKind::Button
        } else {
            start.kind
        };
        self.push_block(Block {
            kind,
            spans,
            quote: start.quote,
            indent: start.indent,
            center: start.center,
            marker: start.marker,
            ..Block::default()
        });
        self.blank += breaks.saturating_sub(1);
    }

    fn push_block(&mut self, mut block: Block) {
        let gap = self.margin + BLANK_LINE * self.blank.min(2) as f32;
        block.gap = if self.blocks.is_empty() { 0 } else { gap.min(MAX_GAP) as u8 };
        self.margin = 0.0;
        self.blank = 0;
        self.blocks.push(block);
    }
}

/// Tags whose content is never shown.
const SKIPPED: &[&str] = &[
    "head", "style", "script", "title", "meta", "link", "noscript", "template", "svg", "math", "object", "iframe",
    "picture", "video", "audio", "map", "input", "select", "textarea", "canvas", "embed",
];

/// Tags that start a new line.
const BLOCKS: &[&str] = &[
    "p", "div", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li", "blockquote", "pre", "table", "tbody",
    "thead", "tfoot", "tr", "td", "th", "center", "section", "article", "header", "footer", "main", "nav",
    "aside", "address", "figure", "figcaption", "dl", "dt", "dd", "form", "fieldset", "caption", "details",
    "summary", "body", "html",
];

/// Space above and below a block, in points: the browser default for the
/// tag, or the inline margin and padding when the sender set them.
fn margins(tag: &str, css: &Css) -> (f32, f32) {
    let default = match tag {
        "p" | "h3" | "h4" | "h5" | "h6" | "dl" | "pre" | "blockquote" => 12.0,
        "h1" => 16.0,
        "h2" => 14.0,
        "ul" | "ol" => 8.0,
        _ => 0.0,
    };
    let side = |prop: &str, idx_top: bool| -> Option<f32> {
        let specific = css.get(&format!("{prop}-{}", if idx_top { "top" } else { "bottom" }));
        specific.and_then(length).or_else(|| {
            let vals: Vec<&str> = css.get(prop)?.split_whitespace().collect();
            let v = match (vals.len(), idx_top) {
                (0, _) => return None,
                (1 | 2, _) | (_, true) => vals[0],
                (_, false) => vals[2],
            };
            length(v)
        })
    };
    let has_margin = css.get("margin").is_some() || css.get("margin-top").is_some() || css.get("margin-bottom").is_some();
    let (mt, mb) = if has_margin {
        (side("margin", true).unwrap_or(0.0), side("margin", false).unwrap_or(0.0))
    } else {
        (default, default)
    };
    let pt = side("padding", true).unwrap_or(0.0);
    let pb = side("padding", false).unwrap_or(0.0);
    ((mt + pt).clamp(0.0, MAX_GAP), (mb + pb).clamp(0.0, MAX_GAP))
}

/// A table width of at least 300px or half the page.
fn is_wide(width: &str) -> bool {
    let width = width.trim();
    match width.strip_suffix('%') {
        Some(p) => p.trim().parse::<f32>().is_ok_and(|p| p >= 50.0),
        None => length(width).is_some_and(|w| w >= 300.0),
    }
}

fn attr<'a>(attrs: &'a [Attribute], name: &str) -> Option<&'a str> {
    attrs.iter().find(|a| &*a.name.local == name).map(|a| &*a.value)
}

fn is_hidden(attrs: &[Attribute], css: &Css) -> bool {
    if attr(attrs, "hidden").is_some() {
        return true;
    }
    if attr(attrs, "class").is_some_and(|c| {
        let c = c.to_ascii_lowercase();
        c.contains("preheader") || c.contains("preview-text")
    }) {
        return true;
    }
    let zero = |v: Option<&str>| v.is_some_and(|v| length(v) == Some(0.0));
    css.get("display").is_some_and(|d| d.starts_with("none"))
        || css.get("visibility").is_some_and(|v| v.starts_with("hidden"))
        || css.get("opacity").is_some_and(|o| o.parse::<f32>() == Ok(0.0))
        || ((zero(css.get("max-height")) || zero(css.get("height")))
            && css.get("overflow").is_some_and(|o| o.starts_with("hidden")))
}

/// Characters email templates use as invisible padding.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}' | '\u{200C}' | '\u{2060}' | '\u{FEFF}' | '\u{034F}' | '\u{00AD}' | '\u{200E}' | '\u{200F}')
}

fn is_safe_link(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    ["https://", "http://", "mailto:", "tel:"].iter().any(|p| lower.starts_with(p))
}

fn current_px(ctx: &Ctx) -> f32 {
    if ctx.size > 0.0 { ctx.size } else { DEFAULT_PX }
}

fn size_of(ctx: &Ctx) -> u8 {
    if ctx.size > 0.0 { ctx.size.clamp(10.0, 36.0).round() as u8 } else { 0 }
}

/// Grey text reads as secondary; any other color set by the sender reads as body text.
fn set_color(ctx: &mut Ctx, value: &str) {
    if let Some((r, g, b)) = parse_color(value) {
        let grey = r.max(g).max(b) - r.min(g).min(b) < 40;
        let luma = (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
        if grey && (90..=210).contains(&luma) {
            ctx.style |= MUTED;
        } else {
            ctx.style &= !MUTED;
        }
    }
}

/// True for a background dark or saturated enough to read as a button or
/// banner, not a white or light grey page.
fn is_colored(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() || value.starts_with("none") || value.starts_with("transparent") || value.starts_with("url(") {
        return false;
    }
    match parse_color(&value) {
        Some((r, g, b)) => r.min(g).min(b) < 200,
        None => false,
    }
}

fn parse_color(value: &str) -> Option<(u8, u8, u8)> {
    let v = value.trim().trim_end_matches("!important").trim().to_ascii_lowercase();
    // Shorthands like `background: #fff url(...)` start with the color.
    let v = v.split_whitespace().next()?;
    if let Some(hex) = v.strip_prefix('#') {
        let hex: String = hex.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        let digit = |i: usize, n: usize| u8::from_str_radix(&hex[i..i + n], 16).ok();
        return match hex.len() {
            3 | 4 => Some((digit(0, 1)? * 17, digit(1, 1)? * 17, digit(2, 1)? * 17)),
            6 | 8 => Some((digit(0, 2)?, digit(2, 2)?, digit(4, 2)?)),
            _ => None,
        };
    }
    if let Some(args) = v.strip_prefix("rgb(").or_else(|| v.strip_prefix("rgba(")) {
        let mut parts = args.trim_end_matches(')').split([',', ' ']).filter(|p| !p.is_empty());
        let mut next = || parts.next()?.trim().parse::<f32>().ok().map(|n| n.clamp(0.0, 255.0) as u8);
        return Some((next()?, next()?, next()?));
    }
    Some(match v {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "gray" | "grey" => (128, 128, 128),
        "darkgray" | "darkgrey" => (169, 169, 169),
        "silver" => (192, 192, 192),
        "lightgray" | "lightgrey" => (211, 211, 211),
        "red" => (255, 0, 0),
        "blue" => (0, 0, 255),
        "green" => (0, 128, 0),
        _ => return None,
    })
}

/// A CSS length in points (`px`, `pt`, `em`, or a bare number).
fn length(v: &str) -> Option<f32> {
    let v = v.trim().trim_end_matches("!important").trim().to_ascii_lowercase();
    let (num, unit) = v.split_at(v.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-')).unwrap_or(v.len()));
    let n: f32 = num.parse().ok()?;
    let px = match unit.trim() {
        "" | "px" => n,
        "pt" => n * 4.0 / 3.0,
        "em" | "rem" => n * DEFAULT_PX,
        _ => return None,
    };
    Some(px.max(0.0))
}

fn css_font_size(v: &str, parent: f32) -> Option<f32> {
    let v = v.trim().trim_end_matches("!important").trim().to_ascii_lowercase();
    let keyword = match v.as_str() {
        "xx-small" => 9.0,
        "x-small" => 10.0,
        "small" => 13.0,
        "medium" => 16.0,
        "large" => 18.0,
        "x-large" => 24.0,
        "xx-large" => 32.0,
        "smaller" => parent * 0.85,
        "larger" => parent * 1.2,
        _ => 0.0,
    };
    if keyword > 0.0 {
        return Some(keyword);
    }
    if let Some(p) = v.strip_suffix('%') {
        return p.trim().parse::<f32>().ok().map(|p| parent * p / 100.0);
    }
    if let Some(e) = v.strip_suffix("em").filter(|_| !v.ends_with("rem")) {
        return e.trim().parse::<f32>().ok().map(|e| parent * e);
    }
    length(&v)
}

/// `<font size="1..7">` in px; size 3 is the default.
fn font_tag_size(v: &str) -> Option<f32> {
    let n: i32 = v.trim().trim_start_matches('+').parse().ok()?;
    let n = if v.trim().starts_with(['+', '-']) { 3 + n } else { n };
    Some(match n.clamp(1, 7) {
        1 => 10.0,
        2 => 13.0,
        3 => return None,
        4 => 18.0,
        5 => 24.0,
        6 => 32.0,
        _ => 36.0,
    })
}

/// Parsed inline `style` declarations, lowercased.
struct Css(Vec<(String, String)>);

impl Css {
    fn parse(style: &str) -> Self {
        Self(
            style
                .split(';')
                .filter_map(|decl| {
                    let (k, v) = decl.split_once(':')?;
                    let v = v.trim().trim_end_matches("!important").trim();
                    Some((k.trim().to_ascii_lowercase(), v.to_ascii_lowercase()))
                })
                .collect(),
        )
    }

    /// The last value set for `prop`, as later declarations win.
    fn get(&self, prop: &str) -> Option<&str> {
        self.0.iter().rev().find(|(k, _)| k == prop).map(|(_, v)| v.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(body: &RichBody) -> Vec<String> {
        body.blocks.iter().map(Block::text).collect()
    }

    #[test]
    fn paragraphs_breaks_and_whitespace() {
        let (b, _) = from_html("<p>Hello   <b>there</b>,\n  friend</p><p>Line one<br>Line two<br></p>");
        assert_eq!(texts(&b), ["Hello there, friend", "Line one\nLine two"]);
        assert_eq!(b.blocks[0].spans[1].text, "there");
        assert_eq!(b.blocks[0].spans[1].style, BOLD);
        assert_eq!(b.blocks[1].gap, 12);
    }

    #[test]
    fn hidden_preheader_goes_to_snippet() {
        let html = r#"<div style="display:none;max-height:0">Your code is ready&zwnj;&nbsp;&zwnj;</div>
            <table><tr><td style="font-size:0">  <span style="font-size:14px">Code: 1234</span></td></tr></table>"#;
        let (b, hidden) = from_html(html);
        assert_eq!(texts(&b), ["Code: 1234"]);
        assert_eq!(hidden, "Your code is ready");
    }

    #[test]
    fn links_lists_and_buttons() {
        let html = r##"<ul><li>One</li><li>Two <a href="https://x.io/2">more</a></li></ul>
            <ol start="3"><li>Three</li></ol>
            <table><tr><td bgcolor="#1a73e8"><a href="https://x.io/go" style="color:#fff;text-decoration:none">Get started</a></td></tr></table>
            <a href="javascript:alert(1)">bad</a>"##;
        let (b, _) = from_html(html);
        assert_eq!(texts(&b), ["One", "Two more", "Three", "Get started", "bad"]);
        assert_eq!(b.blocks[0].marker.as_deref(), Some("•"));
        assert_eq!(b.blocks[2].marker.as_deref(), Some("3."));
        assert_eq!(b.blocks[1].spans[1].link.as_deref(), Some("https://x.io/2"));
        assert_eq!(b.blocks[1].spans[1].style, UNDERLINE);
        assert_eq!(b.blocks[3].kind, BlockKind::Button);
        assert_eq!(b.blocks[4].spans[0].link, None);
    }

    #[test]
    fn images_keep_size_and_link() {
        let html = r#"<p>Hi<img src="https://x.io/a.png" alt="Logo" width="200" style="width:120px;height:40px">
            <img src="https://x.io/p.gif" width="1" height="1"><img src="cid:sig" alt="Signature">
            <a href="https://x.io"><img src="https://x.io/b.png" width="100%"></a></p>"#;
        let (b, _) = from_html(html);
        assert_eq!(b.blocks.len(), 4);
        assert_eq!(texts(&b), ["Hi", "Logo", "Signature", ""]);
        let logo = &b.blocks[1].images[0];
        assert_eq!((logo.width, logo.height, logo.percent), (120, 40, 0));
        assert_eq!(b.blocks[2].spans[0].style, MUTED);
        let banner = &b.blocks[3].images[0];
        assert_eq!((banner.percent, banner.link.as_deref()), (100, Some("https://x.io")));
    }

    #[test]
    fn image_cells_share_a_row() {
        let html = r#"<table><tr><td><a href="https://fb.com"><img src="https://x.io/fb.png" alt="Facebook"></a></td>
            <td><table><tr><td><img src="https://x.io/ig.png" alt="Instagram"></td></tr></table></td></tr></table>"#;
        let (b, _) = from_html(html);
        assert_eq!(b.blocks.len(), 1);
        assert_eq!(b.blocks[0].kind, BlockKind::Images);
        assert_eq!(texts(&b), ["Facebook Instagram"]);
    }

    #[test]
    fn short_table_rows_join() {
        let html = "<table><tr><td><b>App</b></td><td>ChatGPT</td></tr><tr><td>Device</td><td>Chrome</td></tr></table>";
        let (b, _) = from_html(html);
        assert_eq!(texts(&b), ["App   ChatGPT", "Device   Chrome"]);
    }

    #[test]
    fn spacers_become_gaps() {
        let (b, _) = from_html("<div>A</div><p>&nbsp;</p><div>B</div><div><br><br><br><br></div><div>C</div>");
        assert_eq!(texts(&b), ["A", "B", "C"]);
        assert_eq!(b.blocks[1].gap, (12.0 + BLANK_LINE) as u8);
        assert_eq!(b.blocks[2].gap, MAX_GAP as u8);
    }

    #[test]
    fn headings_quotes_and_center() {
        let html = r#"<h1>Title</h1><div style="text-align:center">Mid</div><blockquote>Old <i>text</i></blockquote>"#;
        let (b, _) = from_html(html);
        assert_eq!(texts(&b), ["Title", "Mid", "Old text"]);
        assert_eq!((b.blocks[0].spans[0].size, b.blocks[0].spans[0].style), (24, BOLD));
        assert!(b.blocks[1].center);
        assert_eq!(b.blocks[2].quote, 1);
    }
}
