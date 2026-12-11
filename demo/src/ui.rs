//! Reusable rich UI renderers for email bodies, loading skeletons, and AI summaries/reports.

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui, pos2, vec2};

use crate::theme::{self, Colors};

/// Render a plain-text email body with comfortable typography, styled quoted
/// reply blocks (`> ...`), clean list indentation, and clickable `http(s)` links.
pub fn render_email_body(ui: &mut Ui, body: &str) {
    let c = Colors::of(ui);
    let lines: Vec<&str> = body.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        // Collapse consecutive blank lines into a clean paragraph break.
        if trimmed.is_empty() {
            ui.add_space(8.0);
            while i < lines.len() && lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }

        // Group consecutive quoted lines (`> ...`) into a styled quote container.
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let stripped = lines[i]
                    .trim_start()
                    .trim_start_matches('>')
                    .strip_prefix(' ')
                    .unwrap_or_else(|| lines[i].trim_start().trim_start_matches('>'));
                quote_lines.push(stripped);
                i += 1;
            }
            let quote_text = quote_lines.join("\n");
            let resp = Frame::new()
                .fill(c.bg_sidebar)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin { left: 14, right: 12, top: 8, bottom: 8 })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(&quote_text)
                                .font(theme::font_regular(13.5))
                                .color(c.text_muted),
                        )
                        .wrap()
                        .selectable(true),
                    );
                });
            let r = resp.response.rect;
            let bar = egui::Rect::from_min_size(r.left_top() + vec2(0.0, 2.0), vec2(3.0, (r.height() - 4.0).max(4.0)));
            ui.painter().rect_filled(bar, CornerRadius::same(2), c.border_strong);
            ui.add_space(6.0);
            continue;
        }

        // Styled bullet list items (`• `, `- `, `* `).
        if let Some(rest) = strip_bullet(trimmed) {
            ui.horizontal_top(|ui| {
                ui.add_space(8.0);
                let (dot_rect, _) = ui.allocate_exact_size(vec2(10.0, 18.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 2.4, c.accent);
                ui.add_space(2.0);
                render_line_with_links(ui, rest, 14.5, c.text_primary, c);
            });
            ui.add_space(2.0);
            i += 1;
            continue;
        }

        // Subtle signature divider (`--` or `---`).
        if trimmed == "--" || trimmed == "---" || trimmed == "___" {
            ui.add_space(6.0);
            theme::hdivider(ui);
            ui.add_space(6.0);
            i += 1;
            continue;
        }

        // Group regular non-bullet, non-quote lines in the same paragraph.
        let mut para = Vec::new();
        while i < lines.len() {
            let l = lines[i];
            let t = l.trim();
            if t.is_empty()
                || t.starts_with('>')
                || strip_bullet(t).is_some()
                || t == "--"
                || t == "---"
                || t == "___"
            {
                break;
            }
            para.push(l);
            i += 1;
        }
        let block = para.join("\n");
        if contains_url(&block) {
            for pl in para {
                render_line_with_links(ui, pl, 14.5, c.text_primary, c);
            }
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new(&block)
                        .font(theme::font_regular(14.5))
                        .color(c.text_primary),
                )
                .wrap()
                .selectable(true),
            );
        }
        ui.add_space(3.0);
    }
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

fn contains_url(s: &str) -> bool {
    s.contains("https://") || s.contains("http://")
}

fn render_line_with_links(ui: &mut Ui, line: &str, size: f32, color: Color32, c: Colors) {
    if !contains_url(line) {
        ui.add(
            egui::Label::new(RichText::new(line).font(theme::font_regular(size)).color(color))
                .wrap()
                .selectable(true),
        );
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for token in line.split_whitespace() {
            let trimmed = token.trim_matches(|ch: char| matches!(ch, '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';' | '.'));
            if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
                let display = if trimmed.len() > 64 {
                    format!("{}…", &trimmed[..61])
                } else {
                    trimmed.to_owned()
                };
                ui.hyperlink_to(RichText::new(display).font(theme::font_regular(size)).color(c.accent), trimmed)
                    .on_hover_text(trimmed);
            } else {
                ui.add(egui::Label::new(RichText::new(token).font(theme::font_regular(size)).color(color)).selectable(true));
            }
        }
    });
}
