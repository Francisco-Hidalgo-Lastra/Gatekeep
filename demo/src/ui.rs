//! Renderers for email bodies, loading skeletons, and AI summaries and reports.

use std::sync::Arc;

use eframe::egui::cache::{ComputerMut, FrameCache};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Ui, pos2, vec2};

use crate::body::{self, Block, BlockKind, RichBody, Span};
use crate::theme::{self, Colors};

/// Body text size in points when the email doesn't set one.
const BODY_SIZE: f32 = 14.5;
/// Indent per blockquote level, including its bar.
const QUOTE_STEP: f32 = 14.0;
/// Indent per list level; the item marker sits inside it.
const LIST_STEP: f32 = 24.0;

/// Render an email body the way webmail shows it: proportional text with the
/// sender's paragraphs, headings, emphasis and lists, inline clickable links,
/// and quotes behind a left bar. `rich` is the formatted HTML body; without
/// it, `body` is laid out as plain text.
pub fn render_email_body(ui: &mut Ui, body: &str, rich: Option<&RichBody>) {
    match rich {
        Some(rich) => render_rich(ui, rich),
        None => {
            let parsed = ui.memory_mut(|m| m.caches.cache::<FrameCache<Arc<RichBody>, PlainBodies>>().get(body).clone());
            render_rich(ui, &parsed);
        }
    }
}

/// Plain-text bodies laid out as [`RichBody`], cached while they stay on screen.
#[derive(Default)]
struct PlainBodies;

impl ComputerMut<&str, Arc<RichBody>> for PlainBodies {
    fn compute(&mut self, body: &str) -> Arc<RichBody> {
        Arc::new(RichBody::from_plain(body))
    }
}

fn render_rich(ui: &mut Ui, body: &RichBody) {
    let c = Colors::of(ui);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let mut prev_quote = 0u8;
        for block in &body.blocks {
            let gap = f32::from(block.gap);
            ui.add_space(gap);
            let marker_w = if block.marker.is_some() { LIST_STEP } else { 0.0 };
            let left = f32::from(block.quote) * QUOTE_STEP + f32::from(block.indent) * LIST_STEP - marker_w;
            let row = ui.horizontal_top(|ui| {
                ui.add_space(left.max(0.0));
                if let Some(marker) = &block.marker {
                    paint_marker(ui, marker, block, c);
                }
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    let layout = if block.center {
                        egui::Layout::top_down(egui::Align::Center)
                    } else {
                        egui::Layout::top_down(egui::Align::Min)
                    };
                    ui.with_layout(layout, |ui| match block.kind {
                        BlockKind::Rule => {
                            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
                            ui.painter().rect_filled(rect, CornerRadius::ZERO, c.border_subtle);
                        }
                        BlockKind::Button => email_button(ui, block, c),
                        BlockKind::Text | BlockKind::Pre => text_block(ui, block, c),
                    });
                });
            });
            // Quote bars, joined to the bars of the block above.
            let rect = row.response.rect;
            for depth in 0..block.quote {
                let x = rect.left() + f32::from(depth) * QUOTE_STEP + 1.0;
                let top = if prev_quote > depth { rect.top() - gap } else { rect.top() };
                let bar = egui::Rect::from_min_max(pos2(x, top), pos2(x + 2.0, rect.bottom()));
                ui.painter().rect_filled(bar, CornerRadius::same(1), c.border_strong);
            }
            prev_quote = block.quote;
        }
    });
}

fn span_format(span: &Span, quoted: bool, c: Colors) -> egui::text::TextFormat {
    let size = if span.size == 0 { BODY_SIZE } else { f32::from(span.size) };
    let font_id = if span.style & body::MONO != 0 {
        egui::FontId::monospace(size * 0.9)
    } else if span.style & body::BOLD != 0 {
        theme::font_semibold(size)
    } else {
        theme::font_regular(size)
    };
    let color = if span.link.is_some() {
        c.accent
    } else if quoted || span.style & body::MUTED != 0 {
        c.text_muted
    } else {
        c.text_primary
    };
    let line = |on: bool| if on { Stroke::new(1.0, color) } else { Stroke::NONE };
    egui::text::TextFormat {
        font_id,
        color,
        italics: span.style & body::ITALIC != 0,
        underline: line(span.style & body::UNDERLINE != 0),
        strikethrough: line(span.style & body::STRIKE != 0),
        ..Default::default()
    }
}

/// A paragraph as one selectable label whose link ranges open on click.
fn text_block(ui: &mut Ui, block: &Block, c: Colors) {
    let mut job = egui::text::LayoutJob::default();
    let mut links: Vec<(std::ops::Range<usize>, &str)> = Vec::new();
    let mut chars = 0;
    for span in &block.spans {
        let n = span.text.chars().count();
        if let Some(link) = &span.link {
            links.push((chars..chars + n, link));
        }
        chars += n;
        job.append(&span.text, 0.0, span_format(span, block.quote > 0, c));
    }

    let label = egui::Label::new(job).wrap().selectable(true);
    let (pos, galley, mut response) = label.layout_in_ui(ui);
    let hovered = response
        .hover_pos()
        .and_then(|p| char_at(&galley, p - pos))
        .and_then(|i| links.iter().find(|(r, _)| r.contains(&i)))
        .map(|(_, url)| *url);
    if let Some(url) = hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        if response.clicked() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
        response = response.on_hover_text_at_pointer(link_label(url));
    }
    if ui.is_rect_visible(response.rect) {
        egui::text_selection::LabelSelectionState::label_text_selection(
            ui,
            &response,
            pos,
            galley,
            c.text_primary,
            Stroke::NONE,
        );
    }
}

/// Character index under `local` (relative to the galley origin), if any.
fn char_at(galley: &egui::Galley, local: egui::Vec2) -> Option<usize> {
    use egui::text::CCursor;
    let i = galley.cursor_from_pos(local).index.0;
    [i, i.saturating_sub(1)].into_iter().find(|&j| {
        let a = galley.pos_from_cursor(CCursor::new(j));
        let b = galley.pos_from_cursor(CCursor::new(j + 1));
        (a.top() - b.top()).abs() < 0.5
            && b.left() > a.left()
            && egui::Rect::from_min_max(a.min, b.max).contains(local.to_pos2())
    })
}

/// Link target for a tooltip, shortened when it is a long tracking URL.
fn link_label(url: &str) -> String {
    let url = url.strip_prefix("mailto:").unwrap_or(url);
    if url.chars().count() > 80 {
        format!("{}…", url.chars().take(79).collect::<String>())
    } else {
        url.to_owned()
    }
}

fn paint_marker(ui: &mut Ui, marker: &str, block: &Block, c: Colors) {
    let size = block.spans.first().map_or(0, |s| s.size);
    let size = if size == 0 { BODY_SIZE } else { f32::from(size) };
    let color = if block.quote > 0 { c.text_muted } else { c.text_primary };
    let galley = ui.painter().layout_no_wrap(marker.to_owned(), theme::font_regular(size), color);
    let (rect, _) = ui.allocate_exact_size(vec2(LIST_STEP, galley.size().y), egui::Sense::hover());
    ui.painter().galley(pos2(rect.right() - 8.0 - galley.size().x, rect.top()), galley, color);
}

/// A link the sender styled as a button.
fn email_button(ui: &mut Ui, block: &Block, c: Colors) {
    let text = block.text();
    let url = block.spans.iter().find_map(|s| s.link.as_deref()).unwrap_or_default();
    let size = block.spans.first().map_or(0, |s| s.size);
    let size = if size == 0 { BODY_SIZE } else { f32::from(size).min(18.0) };
    let galley = ui.painter().layout(text, theme::font_semibold(size), Color32::WHITE, ui.available_width() - 32.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + vec2(32.0, 18.0), egui::Sense::click());
    let fill = if response.hovered() { c.accent_hover } else { c.accent };
    ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    }
    response.on_hover_text_at_pointer(link_label(url));
}

/// Render an AI summary or inbox report with clean headings and bullet hierarchy.
pub fn render_ai_text(ui: &mut Ui, text: &str) {
    let c = Colors::of(ui);
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            ui.add_space(5.0);
            continue;
        }
        if let Some(rest) = strip_bullet(line) {
            ui.horizontal_top(|ui| {
                ui.add_space(4.0);
                let (dot_rect, _) = ui.allocate_exact_size(vec2(10.0, 18.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 2.3, c.ai);
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(rest)
                            .font(theme::font_regular(13.8))
                            .color(c.text_primary),
                    )
                    .wrap()
                    .selectable(true),
                );
            });
            ui.add_space(2.0);
            continue;
        }
        // Treat short section headers ending in `:` as crisp SemiBold headings.
        if line.ends_with(':') && line.len() <= 56 && !line.contains(". ") {
            if idx > 0 {
                ui.add_space(6.0);
            }
            ui.add(
                egui::Label::new(theme::semibold(line, 13.5, c.ai))
                    .wrap()
                    .selectable(true),
            );
            ui.add_space(2.0);
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new(line)
                        .font(theme::font_regular(13.8))
                        .color(c.text_primary),
                )
                .wrap()
                .selectable(true),
            );
        }
    }
}

/// Subtle animated skeleton placeholder while an email body is downloading.
pub fn render_body_skeleton(ui: &mut Ui) {
    let c = Colors::of(ui);
    let t = ui.ctx().input(|i| i.time) as f32;
    let pulse = 0.55 + 0.45 * (t * 3.0).sin().abs();
    let bar_color = c.border_subtle.gamma_multiply(0.75 + 0.45 * pulse);

    ui.add_space(6.0);
    let widths = [0.92, 0.98, 0.76, 0.0, 0.88, 0.95, 0.82, 0.52];
    let max_w = ui.available_width().min(680.0);
    for w in widths {
        if w == 0.0 {
            ui.add_space(12.0);
            continue;
        }
        let (rect, _) = ui.allocate_exact_size(vec2(max_w * w, 12.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(6), bar_color);
        ui.add_space(6.0);
    }
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(40));
}

/// Paint a crisp empty-state envelope/inbox illustration inside `size`.
pub fn paint_empty_illustration(ui: &mut Ui, size: f32, icon: crate::icons::Icon) {
    let c = Colors::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), size * 0.5, c.bg_surface);
    ui.painter().circle_stroke(
        rect.center(),
        size * 0.5 - 0.5,
        Stroke::new(1.0, c.border_subtle),
    );
    let inner = egui::Rect::from_center_size(rect.center(), vec2(size * 0.46, size * 0.46));
    crate::icons::paint(ui.painter(), inner, icon, c.text_muted);
    // Subtle decorative accent dot
    ui.painter()
        .circle_filled(pos2(rect.right() - size * 0.16, rect.top() + size * 0.18), 4.0, c.accent_border);
}

fn strip_bullet(s: &str) -> Option<&str> {
    s.strip_prefix("• ")
        .or_else(|| s.strip_prefix("- "))
        .or_else(|| s.strip_prefix("* "))
}
