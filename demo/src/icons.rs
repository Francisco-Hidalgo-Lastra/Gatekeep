//! Minimal, crisp Lucide-style vector icons painted directly with `egui::Painter`.
//!
//! Avoids blurry/inconsistent monochrome emoji glyphs across platforms while
//! staying lightweight with zero image or icon-font dependencies.

use std::f32::consts::{FRAC_PI_2, PI};

use eframe::egui::{Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2, pos2, vec2};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Refresh,
    Trash,
    Ban,
    Sweep,
    Sparkles,
    Sliders,
    Settings,
    Search,
    Mail,
    Inbox,
    Sun,
    Moon,
    Monitor,
    Plus,
    LogOut,
    Check,
    Close,
    ExternalLink,
    Copy,
    AlertTriangle,
    ChevronDown,
    Filter,
    MoreHorizontal,
    Keyboard,
    Eye,
    EyeOff,
    Globe,
    Stop,
    Shield,
    Clock,
}

/// Paint `icon` centered inside `rect` with `color`.
pub fn paint(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let side = rect.width().min(rect.height());
    let r = Rect::from_center_size(rect.center(), Vec2::splat(side));
    let sw = (side * 0.105).clamp(1.25, 2.6);
    let stroke = Stroke::new(sw, color);

    // Map normalized [0..1, 0..1] coordinates into `r`.
    let p = |x: f32, y: f32| -> Pos2 { pos2(r.left() + x * side, r.top() + y * side) };

    match icon {
        Icon::Refresh => {
            let center = r.center();
            let rad = side * 0.36;
            paint_arc(painter, center, rad, -0.55, 4.55, stroke);
            // Arrowhead at top-right of arc
            let tip = pos2(center.x + rad * (-0.55_f32).cos(), center.y + rad * (-0.55_f32).sin());
            painter.line_segment([tip, tip + vec2(-side * 0.20, -side * 0.02)], stroke);
            painter.line_segment([tip, tip + vec2(side * 0.02, -side * 0.20)], stroke);
        }
        Icon::Trash => {
            // Lid + handle
            painter.line_segment([p(0.18, 0.28), p(0.82, 0.28)], stroke);
            painter.line_segment([p(0.38, 0.28), p(0.38, 0.16)], stroke);
            painter.line_segment([p(0.38, 0.16), p(0.62, 0.16)], stroke);
            painter.line_segment([p(0.62, 0.16), p(0.62, 0.28)], stroke);
            // Can body
            let body = [p(0.26, 0.28), p(0.31, 0.84), p(0.69, 0.84), p(0.74, 0.28)];
            painter.add(Shape::line(body.to_vec(), stroke));
            // Inner ribs
            painter.line_segment([p(0.43, 0.44), p(0.45, 0.70)], stroke);
            painter.line_segment([p(0.57, 0.44), p(0.55, 0.70)], stroke);
        }
        Icon::Ban => {
            let c = r.center();
            let rad = side * 0.37;
            painter.circle_stroke(c, rad, stroke);
            let d = rad * 0.707;
            painter.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], stroke);
        }
        Icon::Sweep => {
            // Broom/clean waves
            painter.line_segment([p(0.72, 0.16), p(0.44, 0.56)], stroke);
            let head = [p(0.24, 0.50), p(0.62, 0.68), p(0.50, 0.86), p(0.14, 0.72), p(0.24, 0.50)];
            painter.add(Shape::line(head.to_vec(), stroke));
            painter.line_segment([p(0.34, 0.62), p(0.26, 0.76)], stroke);
            painter.line_segment([p(0.48, 0.68), p(0.40, 0.82)], stroke);
        }
        Icon::Sparkles => {
            // Primary 4-point star
            paint_star4(painter, p(0.44, 0.52), side * 0.34, side * 0.10, color);
            // Small accent star top-right
            paint_star4(painter, p(0.78, 0.24), side * 0.16, side * 0.05, color);
        }
        Icon::Sliders => {
            // 3 horizontal slider tracks with crisp knobs
            for (y, kx) in [(0.25, 0.36), (0.50, 0.68), (0.75, 0.44)] {
                painter.line_segment([p(0.14, y), p(0.86, y)], stroke);
                painter.circle_filled(p(kx, y), (side * 0.11).clamp(1.6, 3.0), color);
            }
        }
        Icon::Settings => {
            let c = r.center();
            painter.circle_stroke(c, side * 0.16, stroke);
            let outer = side * 0.34;
            let inner = side * 0.26;
            for i in 0..8 {
                let a = i as f32 * (PI / 4.0);
                let p0 = pos2(c.x + inner * a.cos(), c.y + inner * a.sin());
                let p1 = pos2(c.x + outer * a.cos(), c.y + outer * a.sin());
                painter.line_segment([p0, p1], Stroke::new(sw * 1.15, color));
            }
            painter.circle_stroke(c, side * 0.27, stroke);
        }
        Icon::Search => {
            let c = p(0.44, 0.44);
            let rad = side * 0.27;
            painter.circle_stroke(c, rad, stroke);
            let start = pos2(c.x + rad * 0.72, c.y + rad * 0.72);
            painter.line_segment([start, p(0.84, 0.84)], stroke);
        }
        Icon::Mail => {
            let box_rect = Rect::from_min_max(p(0.12, 0.22), p(0.88, 0.78));
            painter.rect_stroke(box_rect, CornerRadius::same((side * 0.12) as u8), stroke, StrokeKind::Inside);
            painter.add(Shape::line(vec![p(0.15, 0.27), p(0.50, 0.54), p(0.85, 0.27)], stroke));
        }
        Icon::Inbox => {
            let tray = [
                p(0.16, 0.56),
                p(0.24, 0.22),
                p(0.76, 0.22),
                p(0.84, 0.56),
                p(0.84, 0.78),
                p(0.16, 0.78),
                p(0.16, 0.56),
            ];
            painter.add(Shape::line(tray.to_vec(), stroke));
            let lip = [
                p(0.16, 0.56),
                p(0.36, 0.56),
                p(0.42, 0.66),
                p(0.58, 0.66),
                p(0.64, 0.56),
                p(0.84, 0.56),
            ];
            painter.add(Shape::line(lip.to_vec(), stroke));
        }
        Icon::Sun => {
            let c = r.center();
            painter.circle_stroke(c, side * 0.19, stroke);
            for i in 0..8 {
                let a = i as f32 * (PI / 4.0);
                let p0 = pos2(c.x + side * 0.30 * a.cos(), c.y + side * 0.30 * a.sin());
                let p1 = pos2(c.x + side * 0.41 * a.cos(), c.y + side * 0.41 * a.sin());
                painter.line_segment([p0, p1], stroke);
            }
        }
        Icon::Moon => {
            let c = r.center();
            let rad = side * 0.35;
            paint_arc(painter, c, rad, -0.35, 3.65, stroke);
            let inner_c = pos2(c.x + rad * 0.48, c.y - rad * 0.32);
            paint_arc(painter, inner_c, rad * 0.72, 1.05, 3.30, stroke);
        }
        Icon::Monitor => {
            let screen = Rect::from_min_max(p(0.14, 0.18), p(0.86, 0.66));
            painter.rect_stroke(screen, CornerRadius::same((side * 0.1) as u8), stroke, StrokeKind::Inside);
            painter.line_segment([p(0.50, 0.66), p(0.50, 0.82)], stroke);
            painter.line_segment([p(0.32, 0.82), p(0.68, 0.82)], stroke);
        }
        Icon::Plus => {
            painter.line_segment([p(0.50, 0.20), p(0.50, 0.80)], stroke);
            painter.line_segment([p(0.20, 0.50), p(0.80, 0.50)], stroke);
        }
        Icon::LogOut => {
            painter.add(Shape::line(vec![p(0.46, 0.20), p(0.20, 0.20), p(0.20, 0.80), p(0.46, 0.80)], stroke));
            painter.line_segment([p(0.42, 0.50), p(0.82, 0.50)], stroke);
            painter.add(Shape::line(vec![p(0.66, 0.34), p(0.82, 0.50), p(0.66, 0.66)], stroke));
        }
        Icon::Check => {
            painter.add(Shape::line(vec![p(0.20, 0.54), p(0.42, 0.75), p(0.82, 0.28)], stroke));
        }
        Icon::Close => {
            painter.line_segment([p(0.25, 0.25), p(0.75, 0.75)], stroke);
            painter.line_segment([p(0.75, 0.25), p(0.25, 0.75)], stroke);
        }
        Icon::ExternalLink => {
            painter.add(Shape::line(
                vec![p(0.52, 0.22), p(0.20, 0.22), p(0.20, 0.80), p(0.78, 0.80), p(0.78, 0.48)],
                stroke,
            ));
            painter.line_segment([p(0.48, 0.52), p(0.82, 0.18)], stroke);
            painter.add(Shape::line(vec![p(0.58, 0.18), p(0.82, 0.18), p(0.82, 0.42)], stroke));
        }
        Icon::Copy => {
            let front = Rect::from_min_max(p(0.34, 0.34), p(0.84, 0.84));
            painter.rect_stroke(front, CornerRadius::same((side * 0.1) as u8), stroke, StrokeKind::Inside);
            painter.add(Shape::line(vec![p(0.28, 0.64), p(0.18, 0.64), p(0.18, 0.18), p(0.64, 0.18), p(0.64, 0.28)], stroke));
        }
        Icon::AlertTriangle => {
            painter.add(Shape::line(vec![p(0.50, 0.16), p(0.86, 0.82), p(0.14, 0.82), p(0.50, 0.16)], stroke));
            painter.line_segment([p(0.50, 0.42), p(0.50, 0.60)], stroke);
            painter.circle_filled(p(0.50, 0.71), sw * 0.6, color);
        }
        Icon::ChevronDown => {
            painter.add(Shape::line(vec![p(0.24, 0.38), p(0.50, 0.64), p(0.76, 0.38)], stroke));
        }
        Icon::Filter => {
            let funnel = [
                p(0.16, 0.22),
                p(0.84, 0.22),
                p(0.58, 0.52),
                p(0.58, 0.80),
                p(0.42, 0.72),
                p(0.42, 0.52),
                p(0.16, 0.22),
            ];
            painter.add(Shape::line(funnel.to_vec(), stroke));
        }
        Icon::MoreHorizontal => {
            let dot_r = (side * 0.08).clamp(1.2, 2.2);
            painter.circle_filled(p(0.22, 0.50), dot_r, color);
            painter.circle_filled(p(0.50, 0.50), dot_r, color);
            painter.circle_filled(p(0.78, 0.50), dot_r, color);
        }
        Icon::Keyboard => {
            let board = Rect::from_min_max(p(0.10, 0.24), p(0.90, 0.76));
            painter.rect_stroke(board, CornerRadius::same((side * 0.12) as u8), stroke, StrokeKind::Inside);
            for x in [0.26, 0.42, 0.58, 0.74] {
                painter.circle_filled(p(x, 0.42), sw * 0.5, color);
            }
            painter.line_segment([p(0.32, 0.60), p(0.68, 0.60)], stroke);
        }
        Icon::Eye => {
            let top = [p(0.12, 0.50), p(0.30, 0.28), p(0.50, 0.24), p(0.70, 0.28), p(0.88, 0.50)];
            let bot = [p(0.12, 0.50), p(0.30, 0.72), p(0.50, 0.76), p(0.70, 0.72), p(0.88, 0.50)];
            painter.add(Shape::line(top.to_vec(), stroke));
            painter.add(Shape::line(bot.to_vec(), stroke));
            painter.circle_stroke(p(0.50, 0.50), side * 0.13, stroke);
        }
        Icon::EyeOff => {
            let top = [p(0.12, 0.50), p(0.30, 0.28), p(0.50, 0.24), p(0.70, 0.28), p(0.88, 0.50)];
            let bot = [p(0.12, 0.50), p(0.30, 0.72), p(0.50, 0.76), p(0.70, 0.72), p(0.88, 0.50)];
            painter.add(Shape::line(top.to_vec(), stroke));
            painter.add(Shape::line(bot.to_vec(), stroke));
            painter.line_segment([p(0.18, 0.18), p(0.82, 0.82)], stroke);
        }
        Icon::Globe => {
            let c = r.center();
            let rad = side * 0.37;
            painter.circle_stroke(c, rad, stroke);
            painter.line_segment([pos2(c.x - rad, c.y), pos2(c.x + rad, c.y)], stroke);
            painter.line_segment([pos2(c.x, c.y - rad), pos2(c.x, c.y + rad)], stroke);
            // Vertical meridian curves
            let pts_l: Vec<Pos2> = (0..=10)
                .map(|i| {
                    let t = -FRAC_PI_2 + PI * (i as f32 / 10.0);
                    pos2(c.x - rad * 0.45 * t.cos(), c.y + rad * t.sin())
                })
                .collect();
            let pts_r: Vec<Pos2> = (0..=10)
                .map(|i| {
                    let t = -FRAC_PI_2 + PI * (i as f32 / 10.0);
                    pos2(c.x + rad * 0.45 * t.cos(), c.y + rad * t.sin())
                })
                .collect();
            painter.add(Shape::line(pts_l, stroke));
            painter.add(Shape::line(pts_r, stroke));
        }
        Icon::Stop => {
            let sq = Rect::from_center_size(r.center(), Vec2::splat(side * 0.52));
            painter.rect_filled(sq, CornerRadius::same((side * 0.1) as u8), color);
        }
        Icon::Shield => {
            let pts = [
                p(0.50, 0.14),
                p(0.82, 0.26),
                p(0.78, 0.58),
                p(0.50, 0.86),
                p(0.22, 0.58),
                p(0.18, 0.26),
                p(0.50, 0.14),
            ];
            painter.add(Shape::line(pts.to_vec(), stroke));
        }
        Icon::Clock => {
            let c = r.center();
            painter.circle_stroke(c, side * 0.36, stroke);
            painter.line_segment([c, p(0.50, 0.30)], stroke);
            painter.line_segment([c, p(0.66, 0.56)], stroke);
        }
    }
}

fn paint_arc(painter: &Painter, center: Pos2, radius: f32, start_angle: f32, end_angle: f32, stroke: Stroke) {
    let steps = 20;
    let pts: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            let a = start_angle + (end_angle - start_angle) * t;
            pos2(center.x + radius * a.cos(), center.y + radius * a.sin())
        })
        .collect();
    painter.add(Shape::line(pts, stroke));
}

fn paint_star4(painter: &Painter, center: Pos2, outer: f32, inner: f32, color: Color32) {
    let mut pts = Vec::with_capacity(8);
    for i in 0..8 {
        let rad = if i % 2 == 0 { outer } else { inner };
        let a = -FRAC_PI_2 + i as f32 * (PI / 4.0);
        pts.push(pos2(center.x + rad * a.cos(), center.y + rad * a.sin()));
    }
    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}
