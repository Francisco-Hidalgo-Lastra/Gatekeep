//! A copy of Gatekeep's redesigned signed-in UI driven by fictional data.
//! Actions only change local state, so every window and state can be explored
//! interactively or staged for screenshots.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Local};
use eframe::egui;

use crate::capture::Capture;
use crate::data::{self, Address, Message};
use crate::icons::{self, Icon};
use crate::theme::{self, ButtonVariant, Colors};
use crate::ui as rich_ui;

const AUTO_REFRESH_CHOICES: [u32; 5] = [0, 1, 5, 15, 30];
const TOAST_LIFETIME: Duration = Duration::from_secs(4);
const ROW_HEIGHT: f32 = 82.0;
const TOAST_WIDTH: f32 = 340.0;
/// The fictional INBOX size on the "server".
const TOTAL: usize = 1_284;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ListFilter {
    #[default]
    All,
    Unread,
    Highlighted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BlockedTab {
    #[default]
    All,
    Addresses,
    Domains,
}

#[derive(Clone)]
struct DemoRule {
    name: String,
    enabled: bool,
    desc: String,
    action: &'static str,
    highlight: bool,
}

pub struct DemoApp {
    active: usize,
    theme_pref: egui::ThemePreference,
    messages: Vec<Message>,
    selected: Option<u32>,
    checked: HashSet<u32>,
    total: usize,
    updated: DateTime<Local>,
    auto_refresh: u32,
    list_search: String,
    list_filter: ListFilter,
    focus_search: bool,
    shortcuts_open: bool,
    rules_open: bool,
    rules: Vec<DemoRule>,
    blocked_senders: Vec<String>,
    toasts: Vec<Toast>,
    busy_until: Option<Instant>,
    sweep: Option<Sweep>,
    wipe: Option<String>,
    delete: DeleteDialog,
    blocked: BlockedDialog,
    summary_open_for: HashSet<u32>,
    report_open: bool,
    /// Set by `--screenshot`.
    capture: Option<Capture>,
}

#[derive(Default)]
struct DeleteDialog {
    open: bool,
    from: String,
    subject: String,
    older_than_days: u32,
    raw: String,
    inbox_only: bool,
    searched: Option<String>,
}

#[derive(Default)]
struct BlockedDialog {
    open: bool,
    tab: BlockedTab,
    search: String,
    input: String,
    confirm: Option<String>,
}

struct Sweep {
    title: &'static str,
    note: String,
    started: Instant,
}

struct Toast {
    message: String,
    shown: Instant,
}

enum PaneAction {
    Trash(u32),
    DeleteFrom(String),
    ReviewFrom(String),
    Block(String),
    CopyEmail(String),
    Summarize(u32),
    OpenRules,
}

enum RowAction {
    None,
    Select,
    QuickTrash,
}

impl DemoApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        theme_pref: Option<egui::ThemePreference>,
        capture: Option<Capture>,
    ) -> Self {
        theme::install(&cc.egui_ctx);
        let pref = theme_pref.unwrap_or(egui::ThemePreference::Dark);
        cc.egui_ctx.set_theme(pref);
        let messages = data::messages();
        let selected = messages.first().map(|m| m.uid);
        let checked = messages.iter().skip(3).take(2).map(|m| m.uid).collect();
        let rules = vec![
            DemoRule {
                name: "Team".into(),
                enabled: true,
                desc: "Sender contains \"@contoso.com\"".into(),
                action: "highlight",
                highlight: true,
            },
            DemoRule {
                name: "Newsletters".into(),
                enabled: true,
                desc: "Body contains \"unsubscribe\"".into(),
                action: "mark low priority",
                highlight: false,
            },
            DemoRule {
                name: "Notifications".into(),
                enabled: true,
                desc: "Sender starts with \"noreply@\"".into(),
                action: "mark low priority",
                highlight: false,
            },
        ];
        Self {
            active: 0,
            theme_pref: pref,
            messages,
            selected,
            checked,
            total: TOTAL,
            updated: Local::now(),
            auto_refresh: 5,
            list_search: String::new(),
            list_filter: ListFilter::All,
            focus_search: false,
            shortcuts_open: false,
            rules_open: false,
            rules,
            blocked_senders: data::BLOCKED.iter().map(|s| s.to_string()).collect(),
            toasts: vec![Toast::new("Moved 23 emails from blocked senders to Trash.")],
            busy_until: None,
            sweep: None,
            wipe: None,
            delete: DeleteDialog::default(),
            blocked: BlockedDialog::default(),
            summary_open_for: HashSet::new(),
            report_open: false,
            capture,
        }
    }

    fn busy(&self) -> bool {
        self.busy_until.is_some_and(|t| Instant::now() < t)
    }

    fn fake_work(&mut self, ctx: &egui::Context) {
        self.busy_until = Some(Instant::now() + Duration::from_millis(900));
        ctx.request_repaint_after(Duration::from_millis(950));
    }

    fn toast(&mut self, message: impl Into<String>) {
        self.toasts.push(Toast::new(message));
    }

    fn find(&self, uid: u32) -> Option<usize> {
        self.messages.iter().position(|m| m.uid == uid)
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let needle = self.list_search.trim().to_lowercase();
        self.messages
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                let tab_ok = match self.list_filter {
                    ListFilter::All => true,
                    ListFilter::Unread => m.unread,
                    ListFilter::Highlighted => m.highlight,
                };
                if !tab_ok {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                m.from.name.to_lowercase().contains(&needle)
                    || m.from.email.to_lowercase().contains(&needle)
                    || m.subject.to_lowercase().contains(&needle)
                    || m.snippet.to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn trash_message(&mut self, uid: u32) {
        if self.selected == Some(uid) {
            let pos = self.find(uid);
            self.selected = pos
                .and_then(|p| self.messages.get(p + 1).or_else(|| p.checked_sub(1).and_then(|q| self.messages.get(q))))
                .map(|m| m.uid);
        }
        if let Some(i) = self.find(uid) {
            self.messages.remove(i);
            self.total = self.total.saturating_sub(1);
        }
    }

    fn trash_from(&mut self, sender: &str) -> usize {
        let sender = sender.to_lowercase();
        let uids: Vec<u32> = self
            .messages
            .iter()
            .filter(|m| m.from.email.to_lowercase().ends_with(&sender))
            .map(|m| m.uid)
            .collect();
        for &uid in &uids {
            self.trash_message(uid);
        }
        uids.len()
    }
}

impl Toast {
    fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), shown: Instant::now() }
    }
}

impl DemoApp {
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let c = Colors::of(ui);
        let avail_w = ui.available_width();
        let compact = avail_w < 1080.0;
        let narrow = avail_w < 780.0;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            theme::logo(ui, 26.0);
            if !narrow {
                ui.add_space(2.0);
                ui.label(theme::semibold("Gatekeep", 16.0, c.text_primary));
            }
            ui.add_space(4.0);

            let (active_email, active_provider) = data::ACCOUNTS[self.active];
            let dot_col = if active_provider == "Gmail" {
                egui::Color32::from_rgb(234, 88, 76)
            } else {
                egui::Color32::from_rgb(56, 152, 236)
            };
            let max_acc_w = if narrow { 150.0 } else { 230.0 };
            let acc_btn = egui::Frame::new()
                .fill(c.bg_sidebar)
                .stroke(egui::Stroke::new(1.0, c.border_subtle))
                .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                .inner_margin(egui::Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.set_max_width(max_acc_w);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                        ui.painter().circle_filled(dot.center(), 3.8, dot_col);
                        ui.add(
                            egui::Label::new(theme::semibold(active_email, 13.0, c.text_primary))
                                .truncate()
                                .selectable(false),
                        );
                        let (chev, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                        icons::paint(ui.painter(), chev, Icon::ChevronDown, c.text_muted);
                    });
                })
                .response
                .interact(egui::Sense::click());

            egui::Popup::menu(&acc_btn)
                .id(ui.make_persistent_id("demo_account_menu"))
                .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                .show(|ui| {
                    ui.set_min_width(230.0);
                    for (i, (email, provider)) in data::ACCOUNTS.iter().enumerate() {
                        if ui.selectable_label(self.active == i, format!("{email}  ·  {provider}")).clicked() {
                            self.active = i;
                        }
                    }
                    ui.separator();
                    let _ = theme::button(ui, Some(Icon::Plus), "Add account", ButtonVariant::Ghost);
                    let _ = theme::button(ui, Some(Icon::LogOut), "Sign out this account", ButtonVariant::Ghost);
                    ui.separator();
                    if theme::button(ui, Some(Icon::Trash), "Delete all email…", ButtonVariant::DangerGhost).clicked() {
                        self.wipe = Some(String::new());
                    }
                });

            if !narrow {
                ui.add_space(2.0);
                theme::vdivider(ui, 20.0);
                ui.add_space(2.0);
            }

            let typing = ui.ctx().egui_wants_keyboard_input();
            let refresh_key = ui.input(|i| {
                i.key_pressed(egui::Key::F5) || (!typing && !i.modifiers.any() && i.key_pressed(egui::Key::R))
            });
            if theme::button(ui, Some(Icon::Refresh), if compact { "" } else { "Refresh" }, ButtonVariant::Ghost)
                .on_hover_text("Fetch new mail and sweep blocked senders (F5 or R)")
                .clicked()
                || refresh_key
            {
                self.fake_work(ui.ctx());
                self.updated = Local::now();
            }

            if self.busy() {
                ui.spinner();
                if !narrow {
                    ui.label(egui::RichText::new("Refreshing…").size(12.5).color(c.text_muted));
                }
            } else if !narrow {
                let short_auto = if self.auto_refresh == 0 {
                    "Off".to_owned()
                } else {
                    format!("{}m", self.auto_refresh)
                };
                let auto_btn = theme::button(ui, Some(Icon::Clock), &short_auto, ButtonVariant::Ghost)
                    .on_hover_text(format!("Auto-refresh · Updated {}", self.updated.format("%H:%M")));
                egui::Popup::menu(&auto_btn)
                    .id(ui.make_persistent_id("demo_auto_refresh"))
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                    .show(|ui| {
                        ui.set_min_width(140.0);
                        for m in AUTO_REFRESH_CHOICES {
                            let lbl = if m == 0 { "Off".to_owned() } else { format!("Every {m} min") };
                            if ui.selectable_label(self.auto_refresh == m, lbl).clicked() {
                                self.auto_refresh = m;
                            }
                        }
                    });
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = if narrow { 3.0 } else { 5.0 };

                let (theme_icon, theme_tip) = match self.theme_pref {
                    egui::ThemePreference::System => (Icon::Monitor, "Theme: system"),
                    egui::ThemePreference::Light => (Icon::Sun, "Theme: light"),
                    egui::ThemePreference::Dark => (Icon::Moon, "Theme: dark"),
                };
                if theme::icon_button(ui, theme_icon, theme_tip, ButtonVariant::Ghost).clicked() {
                    self.theme_pref = match self.theme_pref {
                        egui::ThemePreference::Dark => egui::ThemePreference::Light,
                        egui::ThemePreference::Light => egui::ThemePreference::System,
                        egui::ThemePreference::System => egui::ThemePreference::Dark,
                    };
                    ui.ctx().set_theme(self.theme_pref);
                }

                if !narrow {
                    if theme::icon_button(
                        ui,
                        Icon::Keyboard,
                        "Keyboard shortcuts (?)",
                        if self.shortcuts_open { ButtonVariant::Secondary } else { ButtonVariant::Ghost },
                    )
                    .clicked()
                    {
                        self.shortcuts_open = !self.shortcuts_open;
                    }

                    theme::vdivider(ui, 20.0);
                }

                let listed = self.messages.len();
                let listed_str = listed.to_string();
                if theme::button_with_badge(
                    ui,
                    Some(Icon::Sparkles),
                    if compact { "" } else { "Report" },
                    Some(listed_str.as_str()),
                    ButtonVariant::Ai,
                )
                .on_hover_text("Ask Ollama for an AI briefing on every listed email")
                .clicked()
                {
                    self.report_open = !self.report_open;
                }

                if theme::button(
                    ui,
                    Some(Icon::Filter),
                    if compact { "" } else { "Bulk delete" },
                    if self.delete.open { ButtonVariant::Secondary } else { ButtonVariant::Ghost },
                )
                .on_hover_text("Find and move matching emails to Trash")
                .clicked()
                {
                    self.delete.open = !self.delete.open;
                }

                let bn = self.blocked_senders.len();
                let bn_str = bn.to_string();
                if theme::button_with_badge(
                    ui,
                    Some(Icon::Ban),
                    if compact { "" } else { "Blocked" },
                    (bn > 0 && !narrow).then_some(bn_str.as_str()),
                    if self.blocked.open { ButtonVariant::Secondary } else { ButtonVariant::Ghost },
                )
                .on_hover_text("Manage blocked senders and domains")
                .clicked()
                {
                    self.blocked.open = !self.blocked.open;
                }

                let rn = self.rules.iter().filter(|r| r.enabled).count();
                let rn_str = rn.to_string();
                if theme::button_with_badge(
                    ui,
                    Some(Icon::Sliders),
                    if compact { "" } else { "Rules" },
                    (rn > 0 && !narrow).then_some(rn_str.as_str()),
                    if self.rules_open { ButtonVariant::Secondary } else { ButtonVariant::Ghost },
                )
                .on_hover_text("Manage local inbox filter rules")
                .clicked()
                {
                    self.rules_open = !self.rules_open;
                }
            });
        });
    }

    fn message_list(&mut self, ui: &mut egui::Ui) {
        let c = Colors::of(ui);
        let typing = ui.ctx().egui_wants_keyboard_input();
        if !typing {
            if ui.input(|i| !i.modifiers.any() && i.key_pressed(egui::Key::Slash)) {
                self.focus_search = true;
            }
            if ui.input(|i| i.key_pressed(egui::Key::Questionmark)) {
                self.shortcuts_open = !self.shortcuts_open;
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                if !self.list_search.is_empty() {
                    self.list_search.clear();
                } else if !self.checked.is_empty() {
                    self.checked.clear();
                }
            }
        }

        let unread_n = self.messages.iter().filter(|m| m.unread).count();
        let highlight_n = self.messages.iter().filter(|m| m.highlight).count();

        egui::Panel::top("list_header")
            .frame(egui::Frame::new().inner_margin(egui::Margin { left: 10, right: 10, top: 10, bottom: 6 }))
            .show(ui, |ui| {
                let search_id = ui.make_persistent_id("demo_search");
                egui::Frame::new()
                    .fill(c.bg_input)
                    .stroke(egui::Stroke::new(1.0, c.border_subtle))
                    .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                    .inner_margin(egui::Margin::symmetric(9, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let (ic_rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                            icons::paint(ui.painter(), ic_rect, Icon::Search, c.text_muted);

                            let clear_w = if self.list_search.is_empty() { 0.0 } else { 22.0 };
                            let edit = ui.add(
                                egui::TextEdit::singleline(&mut self.list_search)
                                    .id(search_id)
                                    .frame(egui::Frame::NONE)
                                    .hint_text(egui::RichText::new("Filter inbox… (/)").color(c.text_muted))
                                    .desired_width((ui.available_width() - clear_w).max(60.0)),
                            );
                            if self.focus_search {
                                edit.request_focus();
                                self.focus_search = false;
                            }
                            if !self.list_search.is_empty()
                                && theme::icon_button_sized(ui, Icon::Close, 20.0, 11.0, "Clear", ButtonVariant::Ghost)
                                    .clicked()
                            {
                                self.list_search.clear();
                            }
                        });
                    });

                ui.add_space(7.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    let tabs = [
                        (ListFilter::All, "All", self.messages.len()),
                        (ListFilter::Unread, "Unread", unread_n),
                        (ListFilter::Highlighted, "Important", highlight_n),
                    ];
                    for (kind, label, count) in tabs {
                        let active = self.list_filter == kind;
                        let (fill, stroke, fg) = if active {
                            if kind == ListFilter::Highlighted {
                                (c.warning_soft, c.warning_border, c.warning)
                            } else {
                                (c.accent_soft, c.accent_border, c.accent)
                            }
                        } else {
                            (egui::Color32::TRANSPARENT, egui::Color32::TRANSPARENT, c.text_secondary)
                        };
                        let resp = egui::Frame::new()
                            .fill(fill)
                            .stroke(egui::Stroke::new(1.0, stroke))
                            .corner_radius(egui::CornerRadius::same(7))
                            .inner_margin(egui::Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    ui.add(
                                        egui::Label::new(if active {
                                            theme::semibold(label, 12.0, fg)
                                        } else {
                                            egui::RichText::new(label).size(12.0).color(fg)
                                        })
                                        .selectable(false),
                                    );
                                    if count > 0 {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(count.to_string())
                                                    .font(theme::font_semibold(10.5))
                                                    .color(if active { fg } else { c.text_muted }),
                                            )
                                            .selectable(false),
                                        );
                                    }
                                });
                            })
                            .response
                            .interact(egui::Sense::click());
                        if resp.clicked() {
                            self.list_filter = kind;
                        }
                    }
                });

                let checked_n = self.checked.len();
                if checked_n > 0 {
                    ui.add_space(7.0);
                    egui::Frame::new()
                        .fill(c.accent_soft)
                        .stroke(egui::Stroke::new(1.0, c.accent_border))
                        .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(theme::semibold(format!("{checked_n} selected"), 12.5, c.accent));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if theme::button(ui, Some(Icon::Trash), "Delete", ButtonVariant::DangerSolid).clicked() {
                                        let uids: Vec<u32> = self.checked.drain().collect();
                                        for uid in &uids {
                                            self.trash_message(*uid);
                                        }
                                        self.toast(format!("Moved {} emails to Trash.", uids.len()));
                                    }
                                    if theme::button(ui, None, "Clear", ButtonVariant::Ghost).clicked() {
                                        self.checked.clear();
                                    }
                                });
                            });
                        });
                }
            });

        let filtered = self.filtered_indices();
        egui::Panel::bottom("list_footer")
            .frame(egui::Frame::new().fill(c.bg_sidebar).inner_margin(egui::Margin::symmetric(12, 8)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} of {}",
                            theme::fmt_count(self.messages.len()),
                            theme::fmt_count(self.total)
                        ))
                        .size(12.0)
                        .color(c.text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if !filtered.is_empty() {
                            let all_checked = filtered.iter().all(|&i| self.checked.contains(&self.messages[i].uid));
                            if theme::button(ui, None, if all_checked { "Unselect all" } else { "Select all" }, ButtonVariant::Ghost)
                                .clicked()
                            {
                                if all_checked {
                                    for &i in &filtered {
                                        self.checked.remove(&self.messages[i].uid);
                                    }
                                } else {
                                    for &i in &filtered {
                                        self.checked.insert(self.messages[i].uid);
                                    }
                                }
                            }
                        }
                        let _ = theme::button(ui, None, "Load 50 more", ButtonVariant::Secondary);
                    });
                });
            });

        if filtered.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(64.0);
                rich_ui::paint_empty_illustration(ui, 56.0, Icon::Inbox);
                ui.add_space(12.0);
                ui.label(theme::semibold("Nothing in this view", 13.5, c.text_secondary));
            });
            return;
        }

        let step = ui.input(|i| {
            let down = i.key_pressed(egui::Key::ArrowDown)
                || (!typing && !i.modifiers.any() && i.key_pressed(egui::Key::J));
            let up = i.key_pressed(egui::Key::ArrowUp)
                || (!typing && !i.modifiers.any() && i.key_pressed(egui::Key::K));
            down as i32 - up as i32
        });
        if step != 0 && !typing {
            let pos = self
                .selected
                .and_then(|s| filtered.iter().position(|&i| self.messages[i].uid == s));
            let next = match pos {
                Some(p) => (p as i32 + step).clamp(0, filtered.len() as i32 - 1) as usize,
                None => 0,
            };
            self.selected = Some(self.messages[filtered[next]].uid);
        }
        if !typing && ui.input(|i| i.key_pressed(egui::Key::Delete)) && let Some(uid) = self.selected {
            self.trash_message(uid);
            return;
        }
        if !typing
            && ui.input(|i| !i.modifiers.any() && i.key_pressed(egui::Key::X))
            && let Some(uid) = self.selected
        {
            if !self.checked.remove(&uid) {
                self.checked.insert(uid);
            }
        }

        let any_checked = !self.checked.is_empty();
        let mut quick_trash = None;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .id_salt("message_list_scroll")
            .show_rows(ui, ROW_HEIGHT, filtered.len(), |ui, rows| {
                for row in rows {
                    let msg = &self.messages[filtered[row]];
                    let uid = msg.uid;
                    let selected = self.selected == Some(uid);
                    let mut checked = self.checked.contains(&uid);
                    match message_row(ui, msg, selected, &mut checked, any_checked) {
                        RowAction::Select => self.selected = Some(uid),
                        RowAction::QuickTrash => quick_trash = Some(uid),
                        RowAction::None => {}
                    }
                    if checked {
                        self.checked.insert(uid);
                    } else {
                        self.checked.remove(&uid);
                    }
                }
            });
        if let Some(uid) = quick_trash {
            self.trash_message(uid);
        }
    }

    fn reading_pane(&self, ui: &mut egui::Ui) -> Option<PaneAction> {
        let c = Colors::of(ui);
        let Some(i) = self.selected.and_then(|uid| self.find(uid)) else {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.36).max(40.0));
                rich_ui::paint_empty_illustration(ui, 68.0, Icon::Mail);
                ui.add_space(16.0);
                ui.label(theme::semibold("Select a message to read", 16.0, c.text_primary));
            });
            return None;
        };
        let msg = &self.messages[i];
        let mut action = None;

        egui::Panel::top("demo_reading_actions")
            .frame(egui::Frame::new().fill(c.bg_canvas).inner_margin(egui::Margin::symmetric(20, 9)))
            .show(ui, |ui| {
                let compact_pane = ui.available_width() < 640.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    if theme::button(
                        ui,
                        Some(Icon::Trash),
                        if compact_pane { "" } else { "Delete" },
                        ButtonVariant::DangerGhost,
                    )
                    .on_hover_text("Move this email to Trash (Delete key)")
                    .clicked()
                    {
                        action = Some(PaneAction::Trash(msg.uid));
                    }
                    let has_sum = self.summary_open_for.contains(&msg.uid);
                    let sum_lbl = if compact_pane {
                        "AI"
                    } else if has_sum {
                        "Hide summary"
                    } else {
                        "Summarize"
                    };
                    if theme::button(ui, Some(Icon::Sparkles), sum_lbl, ButtonVariant::Ai).clicked() {
                        action = Some(PaneAction::Summarize(msg.uid));
                    }
                    if theme::button(
                        ui,
                        Some(Icon::Sliders),
                        if compact_pane { "" } else { "Create rule" },
                        ButtonVariant::Ghost,
                    )
                    .on_hover_text("Create a filter rule for this sender")
                    .clicked()
                    {
                        action = Some(PaneAction::OpenRules);
                    }

                    theme::vdivider(ui, 20.0);

                    if self.active == 0 {
                        let _ = theme::button(
                            ui,
                            Some(Icon::ExternalLink),
                            if compact_pane { "" } else { "Gmail" },
                            ButtonVariant::Ghost,
                        )
                        .on_hover_text("Open in Gmail");
                    }
                    let from = &msg.from;
                    if theme::button(
                        ui,
                        Some(Icon::Ban),
                        if compact_pane { "" } else { "Block sender" },
                        ButtonVariant::Ghost,
                    )
                    .on_hover_text("Block sender")
                    .clicked()
                    {
                        action = Some(PaneAction::Block(from.email.clone()));
                    }
                    if let Some((_, domain)) = from.email.split_once('@')
                        && theme::button(
                            ui,
                            Some(Icon::Globe),
                            if compact_pane { "" } else { "Block domain" },
                            ButtonVariant::Ghost,
                        )
                        .on_hover_text("Block domain")
                        .clicked()
                    {
                        action = Some(PaneAction::Block(domain.to_owned()));
                    }
                    let more_btn = theme::icon_button(ui, Icon::MoreHorizontal, "More sender actions", ButtonVariant::Ghost);
                    egui::Popup::menu(&more_btn)
                        .id(ui.make_persistent_id(("demo_more", msg.uid)))
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                        .show(|ui| {
                            ui.set_min_width(210.0);
                            if theme::button(ui, Some(Icon::Copy), "Copy sender email", ButtonVariant::Ghost).clicked() {
                                action = Some(PaneAction::CopyEmail(from.email.clone()));
                            }
                            if theme::button(ui, Some(Icon::Filter), "Review sender deletion…", ButtonVariant::Ghost).clicked() {
                                action = Some(PaneAction::ReviewFrom(from.email.clone()));
                            }
                            ui.separator();
                            if theme::button(ui, Some(Icon::Trash), "Delete all from sender", ButtonVariant::DangerGhost).clicked() {
                                action = Some(PaneAction::DeleteFrom(from.email.clone()));
                            }
                        });
                });
            });

        egui::ScrollArea::vertical()
            .id_salt(("body", msg.uid))
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(24, 18))
                    .show(ui, |ui| {
                        ui.set_max_width(ui.available_width().min(820.0));

                        theme::card(ui).inner_margin(20.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(theme::semibold(&msg.subject, 20.5, c.text_primary)).wrap().selectable(true));

                            if msg.unread || !msg.rules.is_empty() {
                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                                    if msg.unread {
                                        theme::badge_pill(ui, "Unread", c.accent_soft, c.accent);
                                    }
                                    for rule in &msg.rules {
                                        let (bg, fg) = if msg.highlight {
                                            (c.warning_soft, c.warning)
                                        } else {
                                            (c.bg_hover, c.text_muted)
                                        };
                                        theme::badge_pill(ui, rule, bg, fg);
                                    }
                                });
                            }

                            ui.add_space(14.0);
                            theme::hdivider(ui);
                            ui.add_space(14.0);

                            let card_avail = ui.available_width();
                            let side_by_side = card_avail >= 390.0;
                            ui.horizontal(|ui| {
                                let name = msg.from.short();
                                let (avatar, _) = ui.allocate_exact_size(egui::vec2(42.0, 42.0), egui::Sense::hover());
                                theme::paint_avatar(ui.painter(), avatar, name, c.dark);
                                ui.add_space(10.0);
                                let date_reserve = if side_by_side { 172.0 } else { 0.0 };
                                ui.vertical(|ui| {
                                    ui.set_max_width((card_avail - 58.0 - date_reserve).max(90.0));
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.add(egui::Label::new(theme::semibold(name, 14.5, c.text_primary)).truncate().selectable(true));
                                    let resp = ui
                                        .add(
                                            egui::Label::new(
                                                egui::RichText::new(&msg.from.email).size(12.5).color(c.text_muted),
                                            )
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                        )
                                        .on_hover_text("Click to copy email address");
                                    if resp.clicked() {
                                        action = Some(PaneAction::CopyEmail(msg.from.email.clone()));
                                    }
                                });
                                if side_by_side {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                                ui.label(
                                                    egui::RichText::new(msg.date.format("%a, %e %b %Y · %H:%M").to_string())
                                                        .size(12.5)
                                                        .color(c.text_secondary),
                                                );
                                            });
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                                ui.label(
                                                    egui::RichText::new(relative_time(msg.date))
                                                        .size(11.5)
                                                        .color(c.text_muted),
                                                );
                                            });
                                        });
                                    });
                                }
                            });
                            if !side_by_side {
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}  ·  {}",
                                        msg.date.format("%a, %e %b %Y · %H:%M"),
                                        relative_time(msg.date)
                                    ))
                                    .size(12.0)
                                    .color(c.text_muted),
                                );
                            }

                            let recipients = [("To", join(&msg.to)), ("Cc", join(&msg.cc))];
                            ui.add_space(12.0);
                            egui::Grid::new("headers").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                                for (name, value) in recipients {
                                    if !value.is_empty() {
                                        ui.label(egui::RichText::new(name).size(12.0).color(c.text_muted));
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(value).size(12.5).color(c.text_secondary),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                        ui.end_row();
                                    }
                                }
                            });
                        });

                        if self.summary_open_for.contains(&msg.uid) {
                            ui.add_space(14.0);
                            let card_resp = egui::Frame::new()
                                .fill(c.ai_soft)
                                .stroke(egui::Stroke::new(1.0, c.ai_border))
                                .corner_radius(egui::CornerRadius::same(theme::CARD_RADIUS))
                                .inner_margin(egui::Margin { left: 18, right: 16, top: 14, bottom: 14 })
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let (ic, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                        icons::paint(ui.painter(), ic, Icon::Sparkles, c.ai);
                                        ui.label(theme::semibold("AI Summary", 13.5, c.ai));
                                        theme::badge_pill(ui, "llama3.2", c.bg_surface, c.text_muted);
                                    });
                                    ui.add_space(8.0);
                                    rich_ui::render_ai_text(
                                        ui,
                                        "Key points:\n- Slides attached for Thursday's Q4 roadmap review.\n- Search indexing pulled forward to November; mobile beta slips 2 weeks.\n- Action requested: review section 3 and confirm sync rewrite timeline before Thursday.",
                                    );
                                });
                            let r = card_resp.response.rect;
                            let strip = egui::Rect::from_min_size(
                                r.left_top() + egui::vec2(0.0, 10.0),
                                egui::vec2(3.0, (r.height() - 20.0).max(8.0)),
                            );
                            ui.painter().rect_filled(strip, egui::CornerRadius::same(2), c.ai);
                        }

                        ui.add_space(14.0);
                        theme::card(ui).inner_margin(egui::Margin::symmetric(22, 20)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            rich_ui::render_email_body(ui, &msg.body, msg.rich.as_ref());
                        });
                    });
            });
        action
    }

    fn rules_window(&mut self, ctx: &egui::Context) {
        if !self.rules_open {
            return;
        }
        let mut open = self.rules_open;
        egui::Window::new("Filter rules")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(500.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.label(
                    egui::RichText::new("Rules run locally on your inbox to highlight, dim, or hide mail without touching the server.")
                        .size(12.5)
                        .color(c.text_muted),
                );
                ui.add_space(10.0);
                for r in &mut self.rules {
                    theme::subtle_card(ui).inner_margin(12.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            theme::toggle_switch(ui, &mut r.enabled);
                            ui.add_space(4.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                ui.horizontal(|ui| {
                                    ui.label(theme::semibold(
                                        &r.name,
                                        13.5,
                                        if r.enabled { c.text_primary } else { c.text_muted },
                                    ));
                                    let (bg, fg) = if r.highlight {
                                        (c.warning_soft, c.warning)
                                    } else {
                                        (c.bg_hover, c.text_secondary)
                                    };
                                    theme::badge_pill(ui, r.action, bg, fg);
                                });
                                ui.label(egui::RichText::new(&r.desc).size(12.0).color(c.text_muted));
                            });
                        });
                    });
                    ui.add_space(6.0);
                }
            });
        self.rules_open = open;
    }

    fn report_window(&mut self, ctx: &egui::Context) {
        if !self.report_open {
            return;
        }
        let mut open = self.report_open;
        egui::Window::new("Inbox AI Report")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .default_height(420.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.horizontal(|ui| {
                    theme::badge_pill(ui, &format!("{} emails covered", self.messages.len()), c.ai_soft, c.ai);
                    theme::badge_pill(ui, "llama3.2", c.bg_hover, c.text_muted);
                });
                ui.add_space(8.0);
                theme::hdivider(ui);
                ui.add_space(10.0);
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    rich_ui::render_ai_text(
                        ui,
                        "Needs attention:\n- Priya Natarajan asked for feedback on section 3 of the Q4 roadmap before Thursday.\n- Dr. Elena Vasquez reminded you about Tuesday's 9:30 AM dental check-up.\n- City Library: 2 books due in 3 days.\n\nWorth knowing:\n- Sam Chen confirmed cabin weekend plans for March 14–16.\n- Northwind Traders shipped order #NW-58213 (mechanical keyboard).\n\nLow-value & newsletters:\n- GitHub (#42 merged), Fourth Coffee birthday offer, Litware Weekly, Alpine Ski House.",
                    );
                });
            });
        self.report_open = open;
    }

    fn shortcuts_window(&mut self, ctx: &egui::Context) {
        if !self.shortcuts_open {
            return;
        }
        let mut open = self.shortcuts_open;
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            open = false;
        }
        egui::Window::new("Keyboard shortcuts")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                let items = [
                    ("j / ↓", "Select next message"),
                    ("k / ↑", "Select previous message"),
                    ("x", "Toggle bulk-select on message"),
                    ("Delete", "Move selected message to Trash"),
                    ("/", "Focus inbox quick filter"),
                    ("r / F5", "Refresh inbox"),
                    ("Esc", "Clear filter or bulk selection"),
                    ("?", "Toggle this shortcuts panel"),
                ];
                egui::Grid::new("demo_shortcuts").num_columns(2).spacing([18.0, 10.0]).show(ui, |ui| {
                    for (k, desc) in items {
                        theme::keycap(ui, k);
                        ui.label(egui::RichText::new(desc).size(13.0).color(c.text_primary));
                        ui.end_row();
                    }
                });
            });
        self.shortcuts_open = open;
    }

    fn delete_window(&mut self, ctx: &egui::Context) {
        let gmail = self.active == 0;
        let (provider, trash) = if gmail { ("Gmail", "Trash") } else { ("Outlook", "Deleted Items") };
        let mut open = self.delete.open;
        let mut trash_from = None;
        egui::Window::new("Bulk delete emails")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(480.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.label(
                    egui::RichText::new(format!(
                        "Search all of the current account and move matching messages to {provider}'s {trash}."
                    ))
                    .size(13.0)
                    .color(c.text_muted),
                );
                ui.add_space(10.0);
                theme::subtle_card(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let f = &mut self.delete;
                    egui::Grid::new("delete_filter").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                        ui.label(theme::semibold("From", 12.5, c.text_secondary));
                        ui.add(egui::TextEdit::singleline(&mut f.from).hint_text("address or domain").desired_width(300.0));
                        ui.end_row();
                        ui.label(theme::semibold("Subject", 12.5, c.text_secondary));
                        ui.add(egui::TextEdit::singleline(&mut f.subject).desired_width(300.0));
                        ui.end_row();
                        ui.label(theme::semibold("Older than", 12.5, c.text_secondary));
                        ui.horizontal(|ui| {
                            ui.add(egui::DragValue::new(&mut f.older_than_days).range(0..=36500).suffix(" d"));
                            for (days, lbl) in [(0, "Any"), (30, "30d"), (90, "90d"), (365, "1y")] {
                                let v = if f.older_than_days == days { ButtonVariant::Secondary } else { ButtonVariant::Ghost };
                                if theme::button(ui, None, lbl, v).clicked() {
                                    f.older_than_days = days;
                                }
                            }
                        });
                        ui.end_row();
                        if gmail {
                            ui.label(theme::semibold("Gmail query", 12.5, c.text_secondary));
                            ui.add(
                                egui::TextEdit::singleline(&mut f.raw)
                                    .hint_text("optional, e.g. has:attachment larger:5M")
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                        }
                        ui.label("");
                        ui.checkbox(&mut f.inbox_only, "Only search inside INBOX");
                        ui.end_row();
                    });
                });
                ui.add_space(10.0);
                let from = self.delete.from.trim().to_owned();
                let ready = !from.is_empty()
                    || !self.delete.subject.trim().is_empty()
                    || self.delete.older_than_days > 0
                    || !self.delete.raw.trim().is_empty();
                if ui
                    .add_enabled_ui(ready, |ui| {
                        theme::button(ui, Some(Icon::Search), "Find matching emails", ButtonVariant::Primary)
                    })
                    .inner
                    .clicked()
                {
                    self.delete.searched = Some(from.clone());
                }
                if self.delete.searched.as_deref() == Some(from.as_str()) {
                    ui.add_space(10.0);
                    theme::hdivider(ui);
                    ui.add_space(10.0);
                    let sample: Vec<&Message> = self
                        .messages
                        .iter()
                        .filter(|m| from.is_empty() || m.from.email.contains(&from))
                        .take(4)
                        .collect();
                    let count = sample.len() * 9 + 5;
                    theme::badge_pill(ui, &format!("{count} emails matched"), c.danger_soft, c.danger);
                    ui.add_space(6.0);
                    theme::subtle_card(ui).inner_margin(10.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for m in sample {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(short_date(m.date)).size(11.5).color(c.text_muted));
                                ui.label(theme::semibold(m.from.short(), 12.5, c.text_primary));
                                ui.add(egui::Label::new(egui::RichText::new(&m.subject).size(12.5).color(c.text_secondary)).truncate());
                            });
                        }
                    });
                    ui.add_space(10.0);
                    if theme::button(ui, Some(Icon::Trash), &format!("Move {count} emails to {trash}"), ButtonVariant::DangerSolid)
                        .clicked()
                    {
                        trash_from = Some((from.clone(), count));
                    }
                }
            });
        if let Some((from, count)) = trash_from {
            self.trash_from(&from);
            self.toast(format!("Moved {count} emails to Trash."));
            self.delete.searched = None;
            open = false;
        }
        self.delete.open = open;
    }

    fn blocked_window(&mut self, ctx: &egui::Context) {
        let mut open = self.blocked.open;
        let mut remove = None;
        let mut add = None;
        let mut sweep = false;
        egui::Window::new("Blocked senders")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_max_width(290.0);
                        ui.label(
                            egui::RichText::new("Blocked addresses and domains are moved to Trash on every refresh across all accounts.")
                                .size(12.5)
                                .color(c.text_muted),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::button(ui, Some(Icon::Sweep), "Sweep now", ButtonVariant::DangerSoft).clicked() {
                            sweep = true;
                        }
                    });
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.blocked.input)
                            .hint_text("news@shop.com or shop.com")
                            .desired_width(ui.available_width() - 88.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (theme::button(ui, Some(Icon::Plus), "Block", ButtonVariant::Primary).clicked() || enter)
                        && !self.blocked.input.trim().is_empty()
                    {
                        add = Some(self.blocked.input.trim().to_lowercase());
                    }
                });
                ui.add_space(10.0);
                theme::hdivider(ui);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.blocked.search)
                            .hint_text("Search blocked list…")
                            .desired_width(210.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        for (tab, lbl) in [(BlockedTab::Domains, "Domains"), (BlockedTab::Addresses, "Addresses"), (BlockedTab::All, "All")] {
                            let v = if self.blocked.tab == tab { ButtonVariant::Secondary } else { ButtonVariant::Ghost };
                            if theme::button(ui, None, lbl, v).clicked() {
                                self.blocked.tab = tab;
                            }
                        }
                    });
                });
                ui.add_space(8.0);
                let needle = self.blocked.search.trim().to_lowercase();
                let mut entries: Vec<(usize, &String)> = self
                    .blocked_senders
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| needle.is_empty() || s.to_lowercase().contains(&needle))
                    .collect();
                entries.sort_by_key(|(_, s)| s.to_lowercase());
                let (emails, domains): (Vec<_>, Vec<_>) = entries.into_iter().partition(|(_, s)| s.contains('@'));
                let show_emails = matches!(self.blocked.tab, BlockedTab::All | BlockedTab::Addresses);
                let show_domains = matches!(self.blocked.tab, BlockedTab::All | BlockedTab::Domains);
                egui::ScrollArea::vertical().max_height(250.0).auto_shrink([false, false]).show(ui, |ui| {
                    for (title, visible, list) in [("Email addresses", show_emails, &emails), ("Domains", show_domains, &domains)] {
                        if !visible || list.is_empty() {
                            continue;
                        }
                        ui.horizontal(|ui| {
                            ui.label(theme::semibold(title, 12.0, c.text_muted));
                            theme::badge_pill(ui, &list.len().to_string(), c.bg_hover, c.text_secondary);
                        });
                        ui.add_space(4.0);
                        for &(i, sender) in list {
                            theme::subtle_card(ui).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let ic = if sender.contains('@') { Icon::Ban } else { Icon::Globe };
                                    let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                                    icons::paint(ui.painter(), r, ic, c.danger);
                                    ui.label(egui::RichText::new(sender).size(13.0).color(c.text_primary));
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if theme::icon_button_sized(ui, Icon::Close, 22.0, 11.0, "Unblock", ButtonVariant::DangerGhost).clicked() {
                                            remove = Some(i);
                                        }
                                    });
                                });
                            });
                            ui.add_space(4.0);
                        }
                        ui.add_space(6.0);
                    }
                });
            });
        self.blocked.open = open;
        if let Some(i) = remove {
            self.blocked_senders.remove(i);
        }
        if let Some(s) = add {
            self.blocked.input.clear();
            self.blocked.confirm = Some(s);
        }
        if sweep {
            self.sweep = Some(Sweep {
                title: "Deleting blocked mail",
                note: "Mail from blocked senders and domains is moved to Trash in every account.".into(),
                started: Instant::now(),
            });
        }
    }

    fn block_confirm_window(&mut self, ctx: &egui::Context) {
        let Some(sender) = self.blocked.confirm.clone() else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("block_confirm")).show(ctx, |ui| {
            let c = Colors::of(ui);
            ui.set_max_width(400.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                icons::paint(ui.painter(), ic, Icon::Ban, c.danger);
                ui.label(theme::semibold(format!("Block {sender}?"), 17.0, c.text_primary));
            });
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("All existing mail from this sender will be moved to Trash across every signed-in account, and future mail on every refresh.")
                    .size(13.0)
                    .color(c.text_secondary),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if theme::button(ui, Some(Icon::Ban), "Block & trash mail", ButtonVariant::DangerSolid).clicked() {
                    decision = Some(true);
                }
                if theme::button(ui, None, "Cancel", ButtonVariant::Secondary).clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    decision = Some(false);
                }
            });
        });
        match decision {
            Some(true) => {
                self.blocked.confirm = None;
                let n = self.trash_from(&sender);
                self.blocked_senders.push(sender);
                self.toast(format!("Moved {} emails from blocked senders to Trash.", n.max(1)));
            }
            Some(false) => self.blocked.confirm = None,
            None => {}
        }
    }

    fn sweep_window(&mut self, ctx: &egui::Context) {
        let Some(sweep) = &self.sweep else { return };
        let fraction = (sweep.started.elapsed().as_secs_f32() / 6.0).min(1.0);
        if fraction >= 1.0 {
            self.sweep = None;
            self.toast("Moved 41 emails from blocked senders to Trash.");
            return;
        }
        let account = (fraction * 2.0) as usize;
        egui::Modal::new(egui::Id::unique("sweep_progress")).show(ctx, |ui| {
            let c = Colors::of(ui);
            ui.set_width(400.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                icons::paint(ui.painter(), ic, Icon::Sweep, c.accent);
                ui.label(theme::semibold(sweep.title, 17.0, c.text_primary));
            });
            ui.add_space(12.0);
            ui.add(egui::ProgressBar::new(fraction).show_percentage().animate(true));
            ui.add_space(8.0);
            ui.label(format!(
                "{}: moving {} of 41 to Trash…",
                data::ACCOUNTS[account.min(1)].0,
                (fraction * 41.0) as usize
            ));
            ui.label(egui::RichText::new(&sweep.note).size(12.0).color(c.text_muted));
        });
        ctx.request_repaint();
    }

    fn wipe_confirm_window(&mut self, ctx: &egui::Context) {
        let account = data::ACCOUNTS[self.active].0;
        let Some(typed) = &mut self.wipe else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("wipe_confirm")).show(ctx, |ui| {
            let c = Colors::of(ui);
            ui.set_max_width(430.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                icons::paint(ui.painter(), ic, Icon::AlertTriangle, c.danger);
                ui.label(theme::semibold("Delete all email in this account?", 17.0, c.text_primary));
            });
            ui.add_space(8.0);
            ui.label(format!(
                "Every email in {account} will be moved to Trash. This covers the whole account, not only INBOX."
            ));
            ui.add_space(10.0);
            ui.label(theme::semibold("Type the email address to confirm:", 12.5, c.text_secondary));
            ui.add_space(4.0);
            ui.add(egui::TextEdit::singleline(typed).hint_text(account).desired_width(f32::INFINITY));
            let matches = typed.trim().eq_ignore_ascii_case(account);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled_ui(matches, |ui| {
                        theme::button(ui, Some(Icon::Trash), "Delete all email", ButtonVariant::DangerSolid)
                    })
                    .inner
                    .clicked()
                {
                    decision = Some(true);
                }
                if theme::button(ui, None, "Cancel", ButtonVariant::Secondary).clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    decision = Some(false);
                }
            });
        });
        match decision {
            Some(true) => {
                self.wipe = None;
                self.sweep = Some(Sweep {
                    title: "Deleting all email",
                    note: format!("Every email in {account} is being moved to Trash."),
                    started: Instant::now(),
                });
            }
            Some(false) => self.wipe = None,
            None => {}
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|t| t.shown.elapsed() < TOAST_LIFETIME);
        if self.toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(50));
        let mut dismiss = None;
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-18.0, -18.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                for (i, t) in self.toasts.iter().enumerate() {
                    let resp = egui::Frame::new()
                        .fill(c.bg_elevated)
                        .stroke(egui::Stroke::new(1.0, c.border_strong))
                        .corner_radius(egui::CornerRadius::same(10))
                        .shadow(ui.visuals().popup_shadow)
                        .inner_margin(egui::Margin { left: 14, right: 12, top: 10, bottom: 10 })
                        .show(ui, |ui| {
                            ui.set_min_width(280.0);
                            ui.set_max_width(TOAST_WIDTH);
                            ui.horizontal(|ui| {
                                let (ic_rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                icons::paint(ui.painter(), ic_rect, Icon::Check, c.success);
                                ui.add(
                                    egui::Label::new(egui::RichText::new(&t.message).size(13.0).color(c.text_primary))
                                        .wrap(),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if theme::icon_button_sized(ui, Icon::Close, 22.0, 11.0, "Dismiss", ButtonVariant::Ghost).clicked() {
                                        dismiss = Some(i);
                                    }
                                });
                            });
                        });
                    let r = resp.response.rect;
                    let strip = egui::Rect::from_min_size(
                        r.left_top() + egui::vec2(0.0, 6.0),
                        egui::vec2(3.0, (r.height() - 12.0).max(6.0)),
                    );
                    ui.painter().rect_filled(strip, egui::CornerRadius::same(2), c.success);
                    let frac = 1.0 - (t.shown.elapsed().as_secs_f32() / TOAST_LIFETIME.as_secs_f32()).clamp(0.0, 1.0);
                    let bar_w = (r.width() - 16.0) * frac;
                    if bar_w > 1.0 {
                        let bar = egui::Rect::from_min_size(egui::pos2(r.left() + 8.0, r.bottom() - 2.5), egui::vec2(bar_w, 2.0));
                        ui.painter().rect_filled(bar, egui::CornerRadius::same(1), c.success.gamma_multiply(0.65));
                    }
                    ui.add_space(8.0);
                }
            });
        if let Some(i) = dismiss {
            self.toasts.remove(i);
        }
    }
}

fn message_row(
    ui: &mut egui::Ui,
    msg: &Message,
    selected: bool,
    checked: &mut bool,
    any_checked: bool,
) -> RowAction {
    let c = Colors::of(ui);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_HEIGHT), egui::Sense::click());
    let hovered = response.hovered() || ui.rect_contains_pointer(rect);
    let card = rect.shrink2(egui::vec2(7.0, 2.5));

    let fill = if selected {
        Some(c.accent_soft)
    } else if *checked {
        Some(c.accent_soft.gamma_multiply(0.65))
    } else if msg.highlight {
        Some(c.warning_soft)
    } else if hovered {
        Some(c.bg_hover)
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter().rect_filled(card, egui::CornerRadius::same(10), fill);
    }
    if selected {
        ui.painter().rect_stroke(
            card,
            egui::CornerRadius::same(10),
            egui::Stroke::new(1.0, c.accent_border),
            egui::StrokeKind::Inside,
        );
        let bar = egui::Rect::from_min_size(card.left_top() + egui::vec2(1.5, 9.0), egui::vec2(3.0, card.height() - 18.0));
        ui.painter().rect_filled(bar, egui::CornerRadius::same(2), c.accent);
    } else if msg.highlight {
        let bar = egui::Rect::from_min_size(card.left_top() + egui::vec2(1.5, 11.0), egui::vec2(2.5, card.height() - 22.0));
        ui.painter().rect_filled(bar, egui::CornerRadius::same(2), c.warning);
    } else if !hovered && !*checked {
        let y = rect.bottom() - 0.5;
        ui.painter().line_segment(
            [egui::pos2(card.left() + 56.0, y), egui::pos2(card.right() - 8.0, y)],
            egui::Stroke::new(1.0, c.border_subtle.gamma_multiply(0.55)),
        );
    }

    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(card.shrink2(egui::vec2(10.0, 8.0))));
    if msg.low_priority && !selected {
        child.multiply_opacity(0.62);
    }
    let sender = msg.from.short();
    let mut action = RowAction::None;
    let mut check_clicked = false;

    child.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 36.0), egui::Sense::hover());
        if msg.unread {
            ui.painter().circle_filled(egui::pos2(dot_rect.left() + 3.0, dot_rect.center().y), 3.2, c.accent);
        }

        let (avatar_rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
        theme::paint_avatar(ui.painter(), avatar_rect, sender, c.dark);
        ui.add_space(10.0);

        let show_controls = hovered || *checked || any_checked;
        let right_reserve = if hovered { 50.0 } else if show_controls { 26.0 } else { 0.0 };

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let text_w = (ui.available_width() - right_reserve).max(80.0);
            ui.set_max_width(text_w);

            let date = short_date(msg.date);
            let date_col = if msg.unread { c.accent } else { c.text_muted };
            let date_font = if msg.unread { theme::font_semibold(11.5) } else { theme::font_regular(11.5) };
            ui.allocate_ui_with_layout(egui::vec2(text_w, 18.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(egui::RichText::new(date).font(date_font).color(date_col)).selectable(false));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let rt = if msg.unread {
                        theme::semibold(sender, 13.5, c.text_primary)
                    } else {
                        egui::RichText::new(sender).font(theme::font_regular(13.5)).color(c.text_secondary)
                    };
                    ui.add(egui::Label::new(rt).truncate().selectable(false));
                });
            });

            let subj_rt = if msg.unread {
                theme::semibold(&msg.subject, 13.0, c.text_primary)
            } else {
                egui::RichText::new(&msg.subject).font(theme::font_regular(13.0)).color(c.text_primary.gamma_multiply(0.88))
            };
            ui.add(egui::Label::new(subj_rt).truncate().selectable(false));

            ui.allocate_ui_with_layout(egui::vec2(text_w, 17.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(&tag) = msg.rules.first() {
                    let (bg, fg) = if msg.highlight { (c.warning_soft, c.warning) } else { (c.bg_elevated, c.text_muted) };
                    theme::badge_pill(ui, tag, bg, fg);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&msg.snippet).font(theme::font_regular(12.0)).color(c.text_muted))
                            .truncate()
                            .selectable(false),
                    );
                });
            });
        });

        if show_controls {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let (cb_box, cb_resp) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
                theme::paint_checkbox(ui.painter(), cb_box.shrink(1.5), *checked, cb_resp.hovered(), c);
                if cb_resp.clicked() {
                    *checked = !*checked;
                    check_clicked = true;
                }
                if hovered
                    && theme::icon_button_sized(ui, Icon::Trash, 22.0, 13.0, "Move to Trash", ButtonVariant::DangerGhost)
                        .clicked()
                {
                    action = RowAction::QuickTrash;
                }
            });
        }
    });

    if matches!(action, RowAction::None) && !check_clicked && response.clicked() {
        action = RowAction::Select;
    }
    action
}

fn short_date(d: DateTime<Local>) -> String {
    let now = Local::now();
    if d.date_naive() == now.date_naive() {
        d.format("%H:%M").to_string()
    } else if d.year() == now.year() {
        d.format("%b %e").to_string()
    } else {
        d.format("%Y-%m-%d").to_string()
    }
}

fn relative_time(d: DateTime<Local>) -> String {
    let secs = (Local::now() - d).num_seconds();
    if secs < 60 {
        "Just now".into()
    } else if secs < 3600 {
        format!("{} min ago", secs / 60)
    } else if secs < 86_400 {
        let h = secs / 3600;
        format!("{h} hr{} ago", if h == 1 { "" } else { "s" })
    } else {
        let days = secs / 86_400;
        format!("{days} day{} ago", if days == 1 { "" } else { "s" })
    }
}

fn join(addrs: &[Address]) -> String {
    addrs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

impl eframe::App for DemoApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let c = Colors::of(ui);
        egui::Panel::top("top_bar")
            .frame(egui::Frame::new().fill(c.bg_surface).inner_margin(egui::Margin::symmetric(14, 9)))
            .show(ui, |ui| self.top_bar(ui));
        let max_list_w = (ui.available_width() * 0.48).clamp(280.0, 560.0);
        egui::Panel::left("message_list")
            .resizable(true)
            .default_size(370.0)
            .size_range(260.0..=max_list_w)
            .frame(egui::Frame::new().fill(c.bg_sidebar))
            .show(ui, |ui| self.message_list(ui));
        let action = egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(c.bg_canvas))
            .show(ui, |ui| self.reading_pane(ui))
            .inner;
        match action {
            Some(PaneAction::Trash(uid)) => self.trash_message(uid),
            Some(PaneAction::DeleteFrom(email)) => {
                let n = self.trash_from(&email);
                self.toast(format!("Moved {n} email{} from {email} to Trash.", if n == 1 { "" } else { "s" }));
            }
            Some(PaneAction::ReviewFrom(email)) => {
                self.delete = DeleteDialog { open: true, from: email, ..Default::default() };
            }
            Some(PaneAction::Block(s)) => self.blocked.confirm = Some(s),
            Some(PaneAction::CopyEmail(email)) => {
                ui.ctx().copy_text(email.clone());
                self.toast(format!("Copied {email}"));
            }
            Some(PaneAction::Summarize(uid)) => {
                if !self.summary_open_for.remove(&uid) {
                    self.summary_open_for.insert(uid);
                }
            }
            Some(PaneAction::OpenRules) => self.rules_open = true,
            None => {}
        }
        let ctx = ui.ctx().clone();
        self.rules_window(&ctx);
        self.report_window(&ctx);
        self.delete_window(&ctx);
        self.blocked_window(&ctx);
        self.block_confirm_window(&ctx);
        self.shortcuts_window(&ctx);
        self.toasts_ui(&ctx);
        self.sweep_window(&ctx);
        self.wipe_confirm_window(&ctx);
        if let Some(capture) = &mut self.capture {
            capture.update(&ctx);
        }
    }
}
