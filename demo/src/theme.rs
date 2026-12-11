//! Look and feel: semantic color tokens, system typography, custom buttons,
//! pills, toggles, avatars, and cards shared across Gatekeep's UI.

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, Painter, Rect,
    Response, RichText, Sense, Shadow, Stroke, StrokeKind, Style, TextStyle, Theme, Ui, Vec2, pos2, vec2,
};

use crate::icons::{self, Icon};

/// Corner radius for buttons, rows, and inputs.
pub const RADIUS: u8 = 8;

/// Corner radius for cards and modals.
pub const CARD_RADIUS: u8 = 12;

/// Font family name for genuine SemiBold weight when available.
pub const SEMIBOLD_FAMILY: &str = "semibold";

/// Curated harmonious avatar colors (softer saturation, high legibility).
const AVATAR_HUES_DARK: [Color32; 8] = [
    Color32::from_rgb(220, 96, 114), // rose
    Color32::from_rgb(224, 134, 68), // terracotta
    Color32::from_rgb(196, 152, 48), // ochre
    Color32::from_rgb(66, 166, 114), // emerald
    Color32::from_rgb(48, 162, 174), // teal
    Color32::from_rgb(76, 132, 228), // cobalt
    Color32::from_rgb(132, 108, 228), // indigo
    Color32::from_rgb(192, 96, 178), // orchid
];

const AVATAR_HUES_LIGHT: [Color32; 8] = [
    Color32::from_rgb(206, 76, 96),
    Color32::from_rgb(208, 114, 48),
    Color32::from_rgb(176, 130, 28),
    Color32::from_rgb(48, 146, 94),
    Color32::from_rgb(32, 142, 154),
    Color32::from_rgb(58, 110, 208),
    Color32::from_rgb(112, 86, 210),
    Color32::from_rgb(174, 76, 160),
];

/// Semantic color palette for the active theme.
#[derive(Debug, Clone, Copy)]
pub struct Colors {
    pub dark: bool,
    pub bg_canvas: Color32,
    pub bg_sidebar: Color32,
    pub bg_surface: Color32,
    pub bg_elevated: Color32,
    pub bg_input: Color32,
    pub bg_hover: Color32,
    pub bg_active: Color32,
    pub border_subtle: Color32,
    pub border_strong: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    pub accent_border: Color32,
    pub ai: Color32,
    pub ai_soft: Color32,
    pub ai_border: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,
    pub danger_border: Color32,
    pub warning: Color32,
    pub warning_soft: Color32,
    pub warning_border: Color32,
    pub success: Color32,
    pub success_soft: Color32,
}

impl Colors {
    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                bg_canvas: Color32::from_rgb(15, 17, 23),
                bg_sidebar: Color32::from_rgb(19, 22, 30),
                bg_surface: Color32::from_rgb(25, 29, 40),
                bg_elevated: Color32::from_rgb(31, 36, 50),
                bg_input: Color32::from_rgb(17, 20, 28),
                bg_hover: Color32::from_rgb(34, 39, 54),
                bg_active: Color32::from_rgb(42, 48, 66),
                border_subtle: Color32::from_rgb(35, 40, 56),
                border_strong: Color32::from_rgb(52, 59, 80),
                text_primary: Color32::from_rgb(241, 243, 249),
                text_secondary: Color32::from_rgb(168, 178, 200),
                text_muted: Color32::from_rgb(106, 116, 142),
                accent: Color32::from_rgb(112, 126, 248),
                accent_hover: Color32::from_rgb(134, 146, 255),
                accent_soft: Color32::from_rgba_unmultiplied(112, 126, 248, 34),
                accent_border: Color32::from_rgba_unmultiplied(112, 126, 248, 92),
                ai: Color32::from_rgb(174, 144, 255),
                ai_soft: Color32::from_rgba_unmultiplied(174, 144, 255, 30),
                ai_border: Color32::from_rgba_unmultiplied(174, 144, 255, 84),
                danger: Color32::from_rgb(236, 94, 110),
                danger_soft: Color32::from_rgba_unmultiplied(236, 94, 110, 32),
                danger_border: Color32::from_rgba_unmultiplied(236, 94, 110, 88),
                warning: Color32::from_rgb(236, 174, 78),
                warning_soft: Color32::from_rgba_unmultiplied(236, 174, 78, 28),
                warning_border: Color32::from_rgba_unmultiplied(236, 174, 78, 80),
                success: Color32::from_rgb(66, 192, 138),
                success_soft: Color32::from_rgba_unmultiplied(66, 192, 138, 32),
            }
        } else {
            Self {
                dark: false,
                bg_canvas: Color32::from_rgb(247, 248, 251),
                bg_sidebar: Color32::from_rgb(241, 243, 248),
                bg_surface: Color32::WHITE,
                bg_elevated: Color32::WHITE,
                bg_input: Color32::WHITE,
                bg_hover: Color32::from_rgb(233, 236, 245),
                bg_active: Color32::from_rgb(223, 228, 240),
                border_subtle: Color32::from_rgb(224, 228, 238),
                border_strong: Color32::from_rgb(198, 205, 220),
                text_primary: Color32::from_rgb(17, 22, 36),
                text_secondary: Color32::from_rgb(72, 82, 106),
                text_muted: Color32::from_rgb(122, 132, 156),
                accent: Color32::from_rgb(76, 92, 230),
                accent_hover: Color32::from_rgb(62, 76, 214),
                accent_soft: Color32::from_rgba_unmultiplied(76, 92, 230, 24),
                accent_border: Color32::from_rgba_unmultiplied(76, 92, 230, 74),
                ai: Color32::from_rgb(124, 58, 237),
                ai_soft: Color32::from_rgba_unmultiplied(124, 58, 237, 20),
                ai_border: Color32::from_rgba_unmultiplied(124, 58, 237, 68),
                danger: Color32::from_rgb(218, 54, 72),
                danger_soft: Color32::from_rgba_unmultiplied(218, 54, 72, 22),
                danger_border: Color32::from_rgba_unmultiplied(218, 54, 72, 72),
                warning: Color32::from_rgb(194, 122, 18),
                warning_soft: Color32::from_rgba_unmultiplied(194, 122, 18, 24),
                warning_border: Color32::from_rgba_unmultiplied(194, 122, 18, 72),
                success: Color32::from_rgb(24, 148, 96),
                success_soft: Color32::from_rgba_unmultiplied(24, 148, 96, 24),
            }
        }
    }

    pub fn of(ui: &Ui) -> Self {
        Self::new(ui.visuals().dark_mode)
    }
}

/// Install fonts and custom light/dark styles on the egui context.
pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.style_mut_of(Theme::Dark, |s| apply(s, true));
    ctx.style_mut_of(Theme::Light, |s| apply(s, false));
}

/// Load a crisp system sans-serif Regular + SemiBold font pair when available,
/// keeping egui's built-in fonts as fallbacks for symbols and portability.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let regular_candidates = [
        "/usr/share/fonts/TTF/FiraSans-Regular.ttf",
        "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
        "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
        "/usr/share/fonts/inter/Inter-Regular.ttf",
        "/usr/share/fonts/cantarell/Cantarell-Regular.otf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/System/Library/Fonts/SFNS.ttf",
        "C:\\Windows\\Fonts\\segoeui.ttf",
    ];
    let semibold_candidates = [
        "/usr/share/fonts/TTF/FiraSans-SemiBold.ttf",
        "/usr/share/fonts/TTF/FiraSans-Medium.ttf",
        "/usr/share/fonts/truetype/inter/Inter-SemiBold.ttf",
        "/usr/share/fonts/inter/Inter-SemiBold.ttf",
        "/usr/share/fonts/cantarell/Cantarell-Bold.otf",
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        "C:\\Windows\\Fonts\\seguisb.ttf",
    ];

    let mut loaded_regular = false;
    for path in regular_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("ui_regular".into(), Arc::new(FontData::from_owned(bytes)));
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
                fam.insert(0, "ui_regular".into());
            }
            loaded_regular = true;
            break;
        }
    }

    let mut semibold_chain = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    for path in semibold_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("ui_semibold".into(), Arc::new(FontData::from_owned(bytes)));
            semibold_chain.insert(0, "ui_semibold".into());
            break;
        }
    }

    if !loaded_regular {
        // Still register the semibold family pointing at default proportional fonts.
    }
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD_FAMILY.into()), semibold_chain);

    ctx.set_fonts(fonts);
}

pub fn font_regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn font_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD_FAMILY.into()))
}

pub fn semibold(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text).font(font_semibold(size)).color(color)
}

fn apply(style: &mut Style, dark: bool) {
    let c = Colors::new(dark);
    let v = &mut style.visuals;
    v.dark_mode = dark;
    v.panel_fill = c.bg_canvas;
    v.window_fill = c.bg_surface;
    v.window_stroke = Stroke::new(1.0, c.border_strong);
    v.window_corner_radius = CornerRadius::same(CARD_RADIUS);
    v.window_shadow = Shadow {
        offset: [0, 14],
        blur: 36,
        spread: 0,
        color: Color32::from_black_alpha(if dark { 170 } else { 42 }),
    };
    v.popup_shadow = Shadow {
        offset: [0, 8],
        blur: 22,
        spread: 0,
        color: Color32::from_black_alpha(if dark { 145 } else { 34 }),
    };
    v.extreme_bg_color = c.bg_input;
    v.faint_bg_color = c.bg_sidebar;
    v.hyperlink_color = c.accent;
    v.warn_fg_color = c.warning;
    v.error_fg_color = c.danger;
    v.selection.bg_fill = c.accent;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.override_text_color = Some(c.text_secondary);

    let radius = CornerRadius::same(RADIUS);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = c.bg_sidebar;
    w.noninteractive.weak_bg_fill = c.bg_sidebar;
    w.noninteractive.bg_stroke = Stroke::new(1.0, c.border_subtle);
    w.noninteractive.fg_stroke = Stroke::new(1.0, c.text_secondary);
    w.noninteractive.corner_radius = radius;

    w.inactive.bg_fill = c.bg_surface;
    w.inactive.weak_bg_fill = c.bg_surface;
    w.inactive.bg_stroke = Stroke::new(1.0, c.border_subtle);
    w.inactive.fg_stroke = Stroke::new(1.0, c.text_primary);
    w.inactive.corner_radius = radius;

    w.hovered.bg_fill = c.bg_hover;
    w.hovered.weak_bg_fill = c.bg_hover;
    w.hovered.bg_stroke = Stroke::new(1.0, c.border_strong);
    w.hovered.fg_stroke = Stroke::new(1.0, c.text_primary);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = c.bg_active;
    w.active.weak_bg_fill = c.bg_active;
    w.active.bg_stroke = Stroke::new(1.0, c.accent);
    w.active.fg_stroke = Stroke::new(1.0, c.text_primary);
    w.active.corner_radius = radius;

    w.open.bg_fill = c.bg_elevated;
    w.open.weak_bg_fill = c.bg_elevated;
    w.open.bg_stroke = Stroke::new(1.0, c.border_strong);
    w.open.fg_stroke = Stroke::new(1.0, c.text_primary);
    w.open.corner_radius = radius;

    let sp = &mut style.spacing;
    sp.item_spacing = vec2(8.0, 8.0);
    sp.button_padding = vec2(10.0, 5.5);
    sp.window_margin = Margin::same(18);
    sp.menu_margin = Margin::same(8);
    sp.interact_size.y = 28.0;
    sp.scroll.bar_width = 6.0;
    sp.scroll.floating = true;

    let fonts = &mut style.text_styles;
    fonts.insert(TextStyle::Heading, font_semibold(21.0));
    fonts.insert(TextStyle::Body, font_regular(14.0));
    fonts.insert(TextStyle::Button, font_regular(13.5));
    fonts.insert(TextStyle::Small, font_regular(11.5));
}

/// Visual tone for custom Gatekeep buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    /// Transparent idle, subtle surface on hover. Great for toolbars.
    Ghost,
    /// Subtle surface with hairline border.
    Secondary,
    /// Solid accent CTA.
    Primary,
    /// Soft violet surface for local AI actions.
    Ai,
    /// Neutral/muted icon that turns soft danger on hover.
    DangerGhost,
    /// Soft tinted danger surface.
    DangerSoft,
    /// Solid red danger confirmation button.
    DangerSolid,
}

/// Draw a sleek button with an optional crisp vector icon, label, and optional micro-badge.
pub fn button(ui: &mut Ui, icon: Option<Icon>, label: &str, variant: ButtonVariant) -> Response {
    button_with_badge(ui, icon, label, None, variant)
}

/// Like [`button`], with an optional compact counter pill on the right.
pub fn button_with_badge(
    ui: &mut Ui,
    icon: Option<Icon>,
    label: &str,
    badge: Option<&str>,
    variant: ButtonVariant,
) -> Response {
    let c = Colors::of(ui);
    let enabled = ui.is_enabled();
    let height = 30.0;
    let icon_sz = 14.5;
    let pad_x = if label.is_empty() { 8.0 } else { 10.0 };
    let gap = 6.0;

    let font = match variant {
        ButtonVariant::Primary | ButtonVariant::DangerSolid => font_semibold(13.0),
        _ => font_regular(13.0),
    };
    let label_galley = if label.is_empty() {
        None
    } else {
        Some(ui.painter().layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER))
    };
    let badge_galley = badge.map(|b| ui.painter().layout_no_wrap(b.to_owned(), font_semibold(11.0), Color32::PLACEHOLDER));

    let mut width = pad_x * 2.0;
    if icon.is_some() {
        width += icon_sz;
        if label_galley.is_some() {
            width += gap;
        }
    }
    if let Some(g) = &label_galley {
        width += g.size().x;
    }
    if let Some(bg) = &badge_galley {
        width += gap + bg.size().x + 10.0;
    }

    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let active = enabled && response.is_pointer_button_down_on();

        let (fill, stroke_col, fg, icon_col) = button_colors(c, variant, hovered, active, enabled);

        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(RADIUS), fill);
        }
        if stroke_col != Color32::TRANSPARENT {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(RADIUS),
                Stroke::new(1.0, stroke_col),
                StrokeKind::Inside,
            );
        }

        let mut x = rect.left() + pad_x;
        let cy = rect.center().y;
        if let Some(ic) = icon {
            let icon_rect = Rect::from_center_size(pos2(x + icon_sz * 0.5, cy), Vec2::splat(icon_sz));
            icons::paint(ui.painter(), icon_rect, ic, icon_col);
            x += icon_sz + gap;
        }
        if let Some(g) = label_galley {
            let gw = g.size().x;
            let text_pos = pos2(x, cy - g.size().y * 0.5);
            ui.painter().galley(text_pos, g, fg);
            x += gw + gap;
        }
        if let Some(bg) = badge_galley {
            let pill_w = bg.size().x + 10.0;
            let pill_h = 18.0;
            let pill = Rect::from_min_size(pos2(x, cy - pill_h * 0.5), vec2(pill_w, pill_h));
            let (pfill, pfg) = match variant {
                ButtonVariant::Ai => (c.ai_soft, c.ai),
                ButtonVariant::Primary | ButtonVariant::DangerSolid => {
                    (Color32::from_white_alpha(45), Color32::WHITE)
                }
                _ => (
                    if hovered { c.bg_active } else { c.border_subtle },
                    if enabled { c.text_secondary } else { c.text_muted },
                ),
            };
            ui.painter().rect_filled(pill, CornerRadius::same(9), pfill);
            ui.painter()
                .galley(pos2(pill.center().x - bg.size().x * 0.5, pill.center().y - bg.size().y * 0.5), bg, pfg);
        }
    }
    response
}

/// Compact square icon-only button with tooltip.
pub fn icon_button(ui: &mut Ui, icon: Icon, tooltip: &str, variant: ButtonVariant) -> Response {
    icon_button_sized(ui, icon, 30.0, 15.0, tooltip, variant)
}

pub fn icon_button_sized(
    ui: &mut Ui,
    icon: Icon,
    box_size: f32,
    icon_size: f32,
    tooltip: &str,
    variant: ButtonVariant,
) -> Response {
    let c = Colors::of(ui);
    let enabled = ui.is_enabled();
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(box_size), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let active = enabled && response.is_pointer_button_down_on();
        let (fill, stroke_col, _, icon_col) = button_colors(c, variant, hovered, active, enabled);
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(RADIUS), fill);
        }
        if stroke_col != Color32::TRANSPARENT {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(RADIUS),
                Stroke::new(1.0, stroke_col),
                StrokeKind::Inside,
            );
        }
        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(icon_size));
        icons::paint(ui.painter(), icon_rect, icon, icon_col);
    }
    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

fn button_colors(
    c: Colors,
    variant: ButtonVariant,
    hovered: bool,
    active: bool,
    enabled: bool,
) -> (Color32, Color32, Color32, Color32) {
    if !enabled {
        return (
            match variant {
                ButtonVariant::Ghost | ButtonVariant::DangerGhost => Color32::TRANSPARENT,
                _ => c.bg_sidebar,
            },
            match variant {
                ButtonVariant::Ghost | ButtonVariant::DangerGhost => Color32::TRANSPARENT,
                _ => c.border_subtle,
            },
            c.text_muted,
            c.text_muted,
        );
    }
    match variant {
        ButtonVariant::Ghost => (
            if active {
                c.bg_active
            } else if hovered {
                c.bg_hover
            } else {
                Color32::TRANSPARENT
            },
            if hovered { c.border_subtle } else { Color32::TRANSPARENT },
            if hovered { c.text_primary } else { c.text_secondary },
            if hovered { c.text_primary } else { c.text_secondary },
        ),
        ButtonVariant::Secondary => (
            if active {
                c.bg_active
            } else if hovered {
                c.bg_hover
            } else {
                c.bg_surface
            },
            if hovered { c.border_strong } else { c.border_subtle },
            c.text_primary,
            if hovered { c.text_primary } else { c.text_secondary },
        ),
        ButtonVariant::Primary => (
            if active {
                c.accent.gamma_multiply(0.88)
            } else if hovered {
                c.accent_hover
            } else {
                c.accent
            },
            Color32::TRANSPARENT,
            Color32::WHITE,
            Color32::WHITE,
        ),
        ButtonVariant::Ai => (
            if active {
                c.ai_border
            } else if hovered {
                c.ai_soft.gamma_multiply(1.35)
            } else {
                c.ai_soft
            },
            if hovered { c.ai } else { c.ai_border },
            if hovered { c.text_primary } else { c.ai },
            c.ai,
        ),
        ButtonVariant::DangerGhost => (
            if active {
                c.danger_border
            } else if hovered {
                c.danger_soft
            } else {
                Color32::TRANSPARENT
            },
            if hovered { c.danger_border } else { Color32::TRANSPARENT },
            if hovered { c.danger } else { c.text_secondary },
            if hovered { c.danger } else { c.text_secondary },
        ),
        ButtonVariant::DangerSoft => (
            if active {
                c.danger_border
            } else if hovered {
                c.danger_soft.gamma_multiply(1.35)
            } else {
                c.danger_soft
            },
            if hovered { c.danger } else { c.danger_border },
            c.danger,
            c.danger,
        ),
        ButtonVariant::DangerSolid => (
            if active {
                c.danger.gamma_multiply(0.85)
            } else if hovered {
                c.danger.gamma_multiply(1.08)
            } else {
                c.danger
            },
            Color32::TRANSPARENT,
            Color32::WHITE,
            Color32::WHITE,
        ),
    }
}

/// Full-width primary button for sign-in and modal CTAs.
pub fn primary_cta(ui: &mut Ui, label: &str) -> Response {
    let c = Colors::of(ui);
    let enabled = ui.is_enabled();
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let active = enabled && response.is_pointer_button_down_on();
        let fill = if !enabled {
            c.border_subtle
        } else if active {
            c.accent.gamma_multiply(0.9)
        } else if hovered {
            c.accent_hover
        } else {
            c.accent
        };
        let fg = if enabled { Color32::WHITE } else { c.text_muted };
        ui.painter().rect_filled(rect, CornerRadius::same(RADIUS), fill);
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            font_semibold(14.0),
            fg,
        );
    }
    response
}

/// Sleek iOS/Linear-style toggle switch.
pub fn toggle_switch(ui: &mut Ui, on: &mut bool) -> Response {
    let c = Colors::of(ui);
    let (rect, mut response) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let anim = ui.ctx().animate_bool_responsive(response.id, *on);
        let fill = if *on {
            c.accent
        } else if response.hovered() {
            c.border_strong
        } else {
            c.border_subtle
        };
        ui.painter().rect_filled(rect, CornerRadius::same(10), fill);
        let r = rect.height() * 0.38;
        let x = egui::lerp((rect.left() + rect.height() * 0.5)..=(rect.right() - rect.height() * 0.5), anim);
        ui.painter().circle_filled(pos2(x, rect.center().y), r, Color32::WHITE);
    }
    response
}

/// Compact rounded badge pill.
pub fn badge_pill(ui: &mut Ui, text: &str, bg: Color32, fg: Color32) {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.add(egui::Label::new(semibold(text, 11.0, fg)).selectable(false));
        });
}

/// Compact keyboard shortcut keycap (`j`, `Del`, `/`).
pub fn keycap(ui: &mut Ui, label: &str) {
    let c = Colors::of(ui);
    Frame::new()
        .fill(c.bg_elevated)
        .stroke(Stroke::new(1.0, c.border_strong))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(label).monospace().size(11.0).color(c.text_primary)).selectable(false));
        });
}

/// A rounded, softly outlined container for grouped content.
pub fn card(ui: &Ui) -> Frame {
    let c = Colors::of(ui);
    Frame::new()
        .fill(c.bg_surface)
        .stroke(Stroke::new(1.0, c.border_subtle))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(16.0)
}

/// A subtle recessed surface (e.g., for filter panels or empty info blocks).
pub fn subtle_card(ui: &Ui) -> Frame {
    let c = Colors::of(ui);
    Frame::new()
        .fill(c.bg_sidebar)
        .stroke(Stroke::new(1.0, c.border_subtle))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(12.0)
}

/// Stable hue index for a sender, so the same person always gets the same avatar.
fn hue_index(name: &str) -> usize {
    name.bytes()
        .fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(usize::from(b.to_ascii_lowercase())))
        % AVATAR_HUES_DARK.len()
}

/// Draw a refined avatar circle with subtle inner ring and SemiBold initial.
pub fn paint_avatar(painter: &Painter, rect: Rect, name: &str, dark: bool) {
    let radius = rect.width().min(rect.height()) / 2.0;
    let palette = if dark { AVATAR_HUES_DARK } else { AVATAR_HUES_LIGHT };
    let base = palette[hue_index(name)];
    painter.circle_filled(rect.center(), radius, base);
    painter.circle_stroke(
        rect.center(),
        radius - 0.75,
        Stroke::new(1.0, Color32::from_white_alpha(if dark { 42 } else { 55 })),
    );
    let initial = name
        .chars()
        .find(|c| c.is_alphabetic())
        .map_or('?', |c| c.to_uppercase().next().unwrap_or(c));
    painter.text(
        rect.center() + vec2(0.0, 0.5),
        Align2::CENTER_CENTER,
        initial,
        font_semibold(radius * 0.88),
        Color32::WHITE,
    );
}

/// Custom crisp rounded checkbox painted directly for rows & lists.
pub fn paint_checkbox(painter: &Painter, rect: Rect, checked: bool, hovered: bool, c: Colors) {
    let r = CornerRadius::same(5);
    if checked {
        painter.rect_filled(rect, r, c.accent);
        icons::paint(painter, rect.shrink(2.5), Icon::Check, Color32::WHITE);
    } else {
        let fill = if hovered { c.bg_hover } else { Color32::TRANSPARENT };
        let stroke = if hovered { c.accent } else { c.border_strong };
        if fill != Color32::TRANSPARENT {
            painter.rect_filled(rect, r, fill);
        }
        painter.rect_stroke(rect, r, Stroke::new(1.25, stroke), StrokeKind::Inside);
    }
}

/// The Gatekeep mark: layered rounded square with crisp inner sheen and monogram.
pub fn logo(ui: &mut Ui, size: f32) {
    let c = Colors::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let rounding = CornerRadius::same((size * 0.28) as u8);
    ui.painter().rect_filled(rect, rounding, c.accent);
    // Subtle top sheen
    let sheen = Rect::from_min_max(rect.left_top(), pos2(rect.right(), rect.top() + size * 0.48));
    ui.painter()
        .rect_filled(sheen, rounding, Color32::from_white_alpha(28));
    ui.painter().rect_stroke(
        rect,
        rounding,
        Stroke::new(1.0, Color32::from_white_alpha(48)),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center() + vec2(0.0, 0.5),
        Align2::CENTER_CENTER,
        "G",
        font_semibold(size * 0.56),
        Color32::WHITE,
    );
}

/// Format an integer with comma thousands separators (`1284` -> `"1,284"`).
pub fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Thin vertical divider for toolbars.
pub fn vdivider(ui: &mut Ui, height: f32) {
    let c = Colors::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(1.0, height), Sense::hover());
    ui.painter()
        .line_segment([pos2(rect.center().x, rect.top()), pos2(rect.center().x, rect.bottom())], Stroke::new(1.0, c.border_subtle));
}

/// Subtle horizontal hairline divider.
pub fn hdivider(ui: &mut Ui) {
    let c = Colors::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .line_segment([pos2(rect.left(), rect.center().y), pos2(rect.right(), rect.center().y)], Stroke::new(1.0, c.border_subtle));
}
