//! The bottom panel: every message with what the (unsaved) policy does to it,
//! and a detail pane explaining why.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use eframe::egui::{
    self, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, TextFormat,
    text::{LayoutJob, TextWrapping},
    vec2,
};
use mailfilter_core::{CondState, Explanation, Policy, PreviewReport, PreviewRow, Rule, Verdict};

use crate::{App, Selection, style};

const ROW_H: f32 = 24.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PreviewTab {
    Visible,
    Blocked,
    Hidden,
    All,
    /// Messages whose visibility differs between the draft and saved policy.
    Changes,
}

pub struct Detail {
    id: i64,
    policy: Policy,
    explanation: Option<Explanation>,
}

/// The "See as Claude" window: the `get_email` result under the draft policy.
pub struct ClaudeView {
    id: i64,
    policy: Option<Policy>,
    view: Option<mailfilter_core::gateway::MessageView>,
    visible: bool,
}

impl ClaudeView {
    pub fn new(id: i64, visible: bool) -> Self {
        Self {
            id,
            policy: None,
            view: None,
            visible,
        }
    }
}

#[derive(PartialEq)]
struct ListKey {
    report: usize,
    saved: usize,
    tab: PreviewTab,
    filter: String,
    rule: Option<(bool, usize)>,
}

pub struct ListCache {
    key: ListKey,
    /// Indices into the draft report's rows.
    rows: Vec<usize>,
}

#[derive(Default, Clone, Copy)]
struct Diff {
    added: usize,
    removed: usize,
}

fn ptr<T>(a: &Arc<T>) -> usize {
    Arc::as_ptr(a) as usize
}

impl App {
    /// Whether the detail pane and "as Claude" window (if open) have loaded.
    #[cfg(test)]
    pub(crate) fn detail_ready(&self) -> bool {
        let detail = self.selected_row.is_none()
            || self
                .detail
                .as_ref()
                .is_some_and(|d| d.explanation.is_some());
        let view = self.claude_view.as_ref().is_none_or(|c| c.view.is_some());
        detail && view
    }

    /// Selected preview row's explanation, computed when the preview engine
    /// is free (it is busy during a run).
    pub(crate) fn update_detail(&mut self) {
        let Some(id) = self.selected_row else {
            self.detail = None;
            return;
        };
        let draft = self.normalized();
        if self
            .detail
            .as_ref()
            .is_some_and(|d| d.id == id && d.policy == draft && d.explanation.is_some())
        {
            return;
        }
        let explanation = match self.preview.try_lock() {
            Ok(mut g) => g.as_mut().and_then(|pv| pv.explain(&draft, id)),
            Err(_) => None,
        };
        self.detail = Some(Detail {
            id,
            policy: draft,
            explanation,
        });
    }

    fn selected_rule(&self) -> Option<(bool, usize)> {
        match self.selection {
            Selection::Allow(i) => Some((true, i)),
            Selection::Deny(i) => Some((false, i)),
            Selection::Settings => None,
        }
    }

    pub(crate) fn preview_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (running, progress, report, saved, error) = {
            let s = self.shared.lock().unwrap();
            (
                s.running,
                s.progress,
                s.report.clone(),
                s.saved.clone(),
                s.error.clone(),
            )
        };
        let dirty = self.dirty();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.strong("What Claude can see");
            if dirty {
                ui.label(RichText::new("· previewing unsaved changes").color(style::AMBER));
            }
            ui.add_space(8.0);
            if running {
                let f = if progress.1 > 0 {
                    progress.0 as f32 / progress.1 as f32
                } else {
                    0.0
                };
                ui.add(
                    egui::ProgressBar::new(f)
                        .desired_width(120.0)
                        .show_percentage(),
                );
                if ui.small_button("Stop").clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                    self.auto_preview = false;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter_text)
                        .hint_text("Search sender, subject, mailbox")
                        .desired_width(220.0),
                );
                if !running && ui.small_button("Refresh").clicked() {
                    self.auto_preview = true;
                    self.shared.lock().unwrap().policy = None;
                    self.start_preview(ctx);
                }
                if !self.auto_preview {
                    ui.label(RichText::new("auto-refresh paused").small().weak());
                }
            });
        });
        if let Some(e) = error {
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "{e}\nGrant Full Disk Access to this app (or the terminal running it) in \
                     System Settings › Privacy & Security."
                ))
                .color(style::RED),
            );
            return;
        }
        let Some(report) = report else {
            ui.add_space(6.0);
            ui.label(RichText::new("Reading your mailbox…").weak());
            return;
        };

        let saved_report = saved
            .filter(|(p, _)| dirty && *p == self.saved)
            .map(|(_, r)| r);
        let diff = saved_report.as_ref().map(|s| diff_counts(&report, s));
        if !dirty && self.preview_tab == PreviewTab::Changes {
            self.preview_tab = PreviewTab::Visible;
        }

        // Tabs, or the rule filter when a rule is selected.
        ui.add_space(4.0);
        let rule = self.selected_rule().filter(|_| self.rule_filter);
        ui.horizontal(|ui| {
            if let Some((allow, i)) = rule {
                let rules = if allow {
                    &self.policy.allow
                } else {
                    &self.policy.deny
                };
                let name = rules.get(i).map_or("", |r| r.name.as_str());
                let count = if allow {
                    report.allow_counts.get(i)
                } else {
                    report.deny_counts.get(i)
                };
                ui.label(
                    RichText::new(format!(
                        "Matches of “{name}”: {}",
                        fmt_n(count.copied().unwrap_or(0))
                    ))
                    .strong()
                    .color(if allow { style::GREEN } else { style::RED }),
                );
                if ui.small_button("Show all mail").clicked() {
                    self.rule_filter = false;
                }
                return;
            }
            let tabs = [
                (
                    PreviewTab::Visible,
                    format!("Visible  {}", fmt_n(report.visible)),
                ),
                (
                    PreviewTab::Blocked,
                    format!("Blocked by deny rules  {}", fmt_n(report.denied)),
                ),
                (
                    PreviewTab::Hidden,
                    format!(
                        "Hidden  {}",
                        fmt_n(report.total - report.visible - report.denied)
                    ),
                ),
                (PreviewTab::All, format!("All  {}", fmt_n(report.total))),
            ];
            for (tab, label) in tabs {
                ui.selectable_value(&mut self.preview_tab, tab, label);
            }
            if let Some(d) = diff {
                ui.selectable_value(
                    &mut self.preview_tab,
                    PreviewTab::Changes,
                    RichText::new(format!(
                        "Changes  +{} −{}",
                        fmt_n(d.added),
                        fmt_n(d.removed)
                    ))
                    .color(style::AMBER),
                );
            }
            if self.selected_rule().is_some() && ui.small_button("Only selected rule").clicked() {
                self.rule_filter = true;
            }
        });
        ui.separator();

        if self.selected_row.is_some() {
            egui::Panel::right("detail")
                .resizable(true)
                .default_size(360.0)
                .min_size(260.0)
                .show(ui, |ui| self.detail_pane(ui, &report, ctx));
        }
        self.message_table(ui, &report, saved_report.as_ref(), rule);
    }

    fn message_table(
        &mut self,
        ui: &mut egui::Ui,
        report: &Arc<PreviewReport>,
        saved: Option<&Arc<PreviewReport>>,
        rule: Option<(bool, usize)>,
    ) {
        let key = ListKey {
            report: ptr(report),
            saved: saved.map_or(0, ptr),
            tab: self.preview_tab,
            filter: self.filter_text.trim().to_lowercase(),
            rule,
        };
        if self.list_cache.as_ref().is_none_or(|c| c.key != key) {
            let rows = filter_rows(report, saved, &key);
            self.list_cache = Some(ListCache { key, rows });
        }
        let rows = &self.list_cache.as_ref().unwrap().rows;

        let widths = Columns::new(ui.available_width());
        header(ui, &widths);
        if rows.is_empty() {
            ui.add_space(12.0);
            ui.label(RichText::new(empty_text(self.preview_tab, rule.is_some())).weak());
            return;
        }
        let policy = &self.policy;
        let mut clicked = None;
        let mut open_view = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, ROW_H, rows.len(), |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for n in range {
                    let row = &report.rows[rows[n]];
                    let selected = self.selected_row == Some(row.id);
                    let resp = draw_row(ui, row, n % 2 == 1, selected, policy, &widths);
                    if resp.double_clicked() {
                        open_view = Some((row.id, row.visible()));
                    } else if resp.clicked() {
                        clicked = Some(row.id);
                    }
                }
            });
        if let Some(id) = clicked {
            self.selected_row = if self.selected_row == Some(id) {
                None
            } else {
                Some(id)
            };
        }
        if let Some((id, visible)) = open_view {
            self.selected_row = Some(id);
            self.claude_view = Some(ClaudeView::new(id, visible));
        }
    }

    fn detail_pane(&mut self, ui: &mut egui::Ui, report: &PreviewReport, ctx: &egui::Context) {
        let Some(id) = self.selected_row else { return };
        let Some(row) = report.rows.iter().find(|r| r.id == id).cloned() else {
            self.selected_row = None;
            return;
        };
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&row.subject).strong().size(15.0)).wrap(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.selected_row = None;
                        }
                    });
                });
                ui.label(if row.from_name.trim().is_empty() {
                    row.from_address.clone()
                } else {
                    format!("{} <{}>", row.from_name, row.from_address)
                });
                ui.label(
                    RichText::new(format!(
                        "{} · {}{}",
                        row.date,
                        row.mailbox,
                        if row.attachments {
                            " · 📎 attachments"
                        } else {
                            ""
                        }
                    ))
                    .weak(),
                );
                ui.add_space(8.0);
                let Some(ex) = self
                    .detail
                    .as_ref()
                    .filter(|d| d.id == id)
                    .and_then(|d| d.explanation.clone())
                else {
                    ui.label(RichText::new("Checking…").weak());
                    ctx.request_repaint_after(Duration::from_millis(150));
                    return;
                };
                verdict_banner(ui, &ex, &self.policy);
                ui.add_space(10.0);
                rule_breakdown(ui, "Allow rules", &ex.allow, false);
                if !ex.deny.is_empty() {
                    ui.add_space(6.0);
                    rule_breakdown(ui, "Deny rules", &ex.deny, true);
                }
                ui.add_space(10.0);
                if ui
                    .button("👁 See as Claude")
                    .on_hover_text("What get_email returns for this email (or double-click a row)")
                    .clicked()
                {
                    self.claude_view = Some(ClaudeView::new(row.id, row.visible()));
                }
                ui.add_space(12.0);
                self.quick_actions(ui, &row);
            });
    }

    fn quick_actions(&mut self, ui: &mut egui::Ui, row: &PreviewRow) {
        let address = row.from_address.trim().to_lowercase();
        if address.is_empty() {
            return;
        }
        let domain = address.rsplit_once('@').map(|(_, d)| d.to_string());
        ui.label(RichText::new("Quick rules").strong());
        ui.horizontal_wrapped(|ui| {
            if row.visible() {
                if ui.button(format!("Block {address}")).clicked() {
                    self.add_quick_rule(false, format!("Block {address}"), address.clone());
                }
            } else {
                if ui.button(format!("Allow {address}")).clicked() {
                    self.add_quick_rule(true, format!("From {address}"), address.clone());
                }
                if let Some(d) = &domain
                    && ui.button(format!("Allow all of {d}")).clicked()
                {
                    self.add_quick_rule(true, format!("From {d}"), d.clone());
                }
            }
        });
        ui.label(
            RichText::new("Adds a new rule; review it, then save.")
                .small()
                .weak(),
        );
    }

    fn add_quick_rule(&mut self, allow: bool, name: String, from: String) {
        let rule = Rule {
            name,
            from: vec![from],
            ..Default::default()
        };
        let rules = if allow {
            &mut self.policy.allow
        } else {
            &mut self.policy.deny
        };
        rules.push(rule);
        let i = rules.len() - 1;
        self.selection = if allow {
            Selection::Allow(i)
        } else {
            Selection::Deny(i)
        };
        self.rule_filter = false;
        self.edited();
    }
}

impl App {
    /// The floating "See as Claude" window.
    pub(crate) fn claude_window(&mut self, ctx: &egui::Context) {
        let Some(cv) = &mut self.claude_view else {
            return;
        };
        let draft = {
            let mut p = self.policy.clone();
            p.normalize();
            p
        };
        if cv.policy.as_ref() != Some(&draft)
            && let Ok(mut g) = self.preview.try_lock()
            && let Some(pv) = g.as_mut()
        {
            cv.view = pv.as_claude_sees_it(&draft, cv.id);
            cv.policy = Some(draft.clone());
        }
        let visible_now = self
            .shared
            .lock()
            .unwrap()
            .report
            .as_ref()
            .and_then(|r| r.rows.iter().find(|r| r.id == cv.id).map(|r| r.visible()))
            .unwrap_or(cv.visible);
        let mut open = true;
        egui::Window::new("As Claude sees it")
            .id(egui::Id::unique("claude_view"))
            .open(&mut open)
            .default_size([620.0, 560.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                let Some(v) = &cv.view else {
                    ui.label(RichText::new("Loading…").weak());
                    ctx.request_repaint_after(Duration::from_millis(150));
                    return;
                };
                let (text, color) = if visible_now {
                    ("Claude can open this email. This is exactly what get_email returns.", style::GREEN)
                } else {
                    (
                        "Claude can't open this email under the current policy (“message not found”). \
                         Shown for reference: what it would receive if a rule allowed it.",
                        style::AMBER,
                    )
                };
                ui.label(RichText::new(text).color(color));
                ui.separator();
                let s = &v.summary;
                egui::Grid::new("claude_view_headers").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                    let mut row = |k: &str, val: String| {
                        ui.label(RichText::new(k).weak());
                        ui.add(egui::Label::new(val).wrap());
                        ui.end_row();
                    };
                    row("Subject", s.subject.clone());
                    row("From", if s.from_name.is_empty() { s.from.clone() } else { format!("{} <{}>", s.from_name, s.from) });
                    let addrs = |a: &[mailfilter_core::gateway::Address]| {
                        a.iter().map(|a| a.address.clone()).collect::<Vec<_>>().join(", ")
                    };
                    row("To", addrs(&v.to_full));
                    if !v.cc.is_empty() {
                        row("Cc", addrs(&v.cc));
                    }
                    row("Date", s.date.clone());
                    row("Mailbox", s.mailbox.clone());
                    if !v.attachments.is_empty() {
                        let list = v
                            .attachments
                            .iter()
                            .map(|a| {
                                format!(
                                    "{} ({}{}){}",
                                    a.name,
                                    a.mime_type,
                                    a.size_bytes.map(|b| format!(", {:.0} KB", b as f64 / 1024.0)).unwrap_or_default(),
                                    if a.available { "" } else { " – not downloaded" }
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        row("Attachments", list);
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let mut body = v.body.clone();
                    ui.add(
                        egui::TextEdit::multiline(&mut body)
                            .interactive(true)
                            .desired_width(f32::INFINITY)
                            .font(egui::TextStyle::Monospace)
                            .code_editor(),
                    );
                    if v.body_truncated {
                        ui.label(RichText::new("Truncated by the “Max body length” setting.").small().weak());
                    }
                });
            });
        if !open {
            self.claude_view = None;
        }
    }
}

fn filter_rows(
    report: &PreviewReport,
    saved: Option<&Arc<PreviewReport>>,
    key: &ListKey,
) -> Vec<usize> {
    let saved_visible: Option<HashMap<i64, bool>> = (key.tab == PreviewTab::Changes)
        .then(|| saved.map(|s| s.rows.iter().map(|r| (r.id, r.visible())).collect()))
        .flatten();
    let q = &key.filter;
    report
        .rows
        .iter()
        .enumerate()
        .filter(|(_, r)| match key.rule {
            Some((true, i)) => i < 64 && r.allow_hits & (1 << i) != 0,
            Some((false, i)) => i < 64 && r.deny_hits & (1 << i) != 0,
            None => match key.tab {
                PreviewTab::Visible => r.visible(),
                PreviewTab::Blocked => matches!(r.verdict, Verdict::Denied(_)),
                PreviewTab::Hidden => !r.visible(),
                PreviewTab::All => true,
                PreviewTab::Changes => saved_visible
                    .as_ref()
                    .is_some_and(|m| m.get(&r.id).copied().unwrap_or(false) != r.visible()),
            },
        })
        .filter(|(_, r)| {
            q.is_empty()
                || r.subject.to_lowercase().contains(q)
                || r.from_address.to_lowercase().contains(q)
                || r.from_name.to_lowercase().contains(q)
                || r.mailbox.to_lowercase().contains(q)
        })
        .map(|(i, _)| i)
        .collect()
}

fn diff_counts(draft: &PreviewReport, saved: &PreviewReport) -> Diff {
    let before: HashMap<i64, bool> = saved.rows.iter().map(|r| (r.id, r.visible())).collect();
    let mut d = Diff::default();
    for r in draft.rows.iter() {
        match (before.get(&r.id).copied().unwrap_or(false), r.visible()) {
            (false, true) => d.added += 1,
            (true, false) => d.removed += 1,
            _ => {}
        }
    }
    d
}

fn empty_text(tab: PreviewTab, rule: bool) -> &'static str {
    if rule {
        return "This rule doesn't match any mail yet.";
    }
    match tab {
        PreviewTab::Visible => "Claude can't see any mail with this policy.",
        PreviewTab::Blocked => "No mail is blocked by a deny rule.",
        PreviewTab::Changes => "Your unsaved edits don't change what Claude can see.",
        _ => "No messages.",
    }
}

/// Column layout. Columns: 0 status dot, 1 date, 2 sender, 3 subject
/// (flexible), 4 mailbox, 5 rule. Mailbox, then rule, are dropped when the
/// table is narrow (the dot color still shows the verdict).
struct Columns {
    /// (column, x start, x end) relative to the row.
    cols: Vec<(usize, f32, f32)>,
}

impl Columns {
    fn new(width: f32) -> Self {
        let (date, from) = if width < 640.0 {
            (112.0, 150.0)
        } else {
            (128.0, 200.0)
        };
        let mut fixed: Vec<(usize, f32)> = vec![(0, 22.0), (1, date), (2, from)];
        let mut tail: Vec<(usize, f32)> = vec![];
        if width >= 680.0 {
            tail.push((5, 150.0));
        }
        if width >= 820.0 {
            tail.insert(0, (4, 130.0));
        }
        let used: f32 = fixed.iter().chain(&tail).map(|(_, w)| w).sum();
        fixed.push((3, (width - used).max(80.0)));
        fixed.extend(tail);
        let mut x = 0.0;
        let cols = fixed
            .into_iter()
            .map(|(c, w)| {
                let start = x;
                x += w;
                (c, start, x)
            })
            .collect();
        Self { cols }
    }

    fn cell(&self, rect: Rect, col: usize) -> Option<Rect> {
        self.cols.iter().find(|(c, ..)| *c == col).map(|(_, a, b)| {
            Rect::from_x_y_ranges(rect.left() + a..=rect.left() + b, rect.y_range())
        })
    }
}

fn header(ui: &mut egui::Ui, cols: &Columns) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
    let color = ui.visuals().weak_text_color();
    for (col, label) in [
        (1, "Date"),
        (2, "From"),
        (3, "Subject"),
        (4, "Mailbox"),
        (5, "Rule"),
    ] {
        if let Some(r) = cols.cell(rect, col) {
            text_cell(ui, r, label, FontId::proportional(12.0), color);
        }
    }
}

fn draw_row(
    ui: &mut egui::Ui,
    row: &PreviewRow,
    odd: bool,
    selected: bool,
    policy: &Policy,
    cols: &Columns,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
    let visuals = ui.visuals();
    let bg = if selected {
        visuals.selection.bg_fill
    } else if resp.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else if odd {
        visuals.faint_bg_color
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 3.0, bg);
    let text = visuals.text_color();
    let weak = visuals.weak_text_color();

    let dot = cols
        .cell(rect, 0)
        .map_or(rect.left_center(), |r| r.center());
    match row.verdict {
        Verdict::Allowed(_) => ui.painter().circle_filled(dot, 4.5, style::GREEN),
        Verdict::Denied(_) => ui.painter().circle_filled(dot, 4.5, style::RED),
        _ => ui
            .painter()
            .circle_stroke(dot, 4.0, Stroke::new(1.2, style::GREY)),
    };
    let body = FontId::proportional(13.5);
    let small = FontId::proportional(12.5);
    let cell = |col: usize, s: &str, font: FontId, color: Color32| {
        if let Some(r) = cols.cell(rect, col) {
            text_cell(ui, r, s, font, color);
        }
    };
    cell(1, &row.date, small.clone(), weak);
    cell(2, row.from_display(), body.clone(), text);
    let subject = if row.attachments {
        format!("📎 {}", row.subject)
    } else {
        row.subject.clone()
    };
    cell(3, &subject, body, text);
    cell(4, &row.mailbox, small.clone(), weak);
    let (label, color) = match row.verdict {
        Verdict::Allowed(i) => (
            policy
                .allow
                .get(i)
                .map_or(String::new(), |r| r.name.clone()),
            style::GREEN,
        ),
        Verdict::Denied(i) => (
            policy
                .deny
                .get(i)
                .map_or(String::new(), |r| format!("✖ {}", r.name)),
            style::RED,
        ),
        Verdict::Excluded => ("excluded".into(), weak),
        Verdict::NoMatch => (String::new(), weak),
    };
    cell(5, &label, small, color);
    resp.on_hover_text(format!("{}\n{}", row.subject, row.from_address))
}

/// Single-line text, left-aligned and vertically centered, cut with "…".
fn text_cell(ui: &egui::Ui, rect: Rect, text: &str, font: FontId, color: Color32) {
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat::simple(font, color));
    job.wrap = TextWrapping {
        max_width: (rect.width() - 10.0).max(10.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.painter().layout_job(job);
    let pos =
        Align2::LEFT_CENTER.align_size_within_rect(galley.size(), rect.shrink2(vec2(5.0, 0.0)));
    ui.painter().galley(pos.min, galley, color);
}

fn verdict_banner(ui: &mut egui::Ui, ex: &Explanation, policy: &Policy) {
    let name = |rules: &[Rule], i: usize| rules.get(i).map_or(String::new(), |r| r.name.clone());
    let (title, detail, color) = match &ex.verdict {
        Verdict::Allowed(i) => (
            "Visible to Claude",
            format!("Allowed by “{}”.", name(&policy.allow, *i)),
            style::GREEN,
        ),
        Verdict::Denied(i) => (
            "Hidden from Claude",
            format!("Blocked by deny rule “{}”.", name(&policy.deny, *i)),
            style::RED,
        ),
        Verdict::Excluded => (
            "Hidden from Claude",
            format!(
                "{}.",
                ex.excluded_reason
                    .clone()
                    .unwrap_or_else(|| "Excluded".into())
            ),
            style::GREY,
        ),
        Verdict::NoMatch => (
            "Hidden from Claude",
            "No allow rule matches this email.".into(),
            style::GREY,
        ),
    };
    egui::Frame::new()
        .fill(color.gamma_multiply(0.15))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.6)))
        .corner_radius(6.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().color(color));
            ui.label(detail);
        });
}

fn rule_breakdown(
    ui: &mut egui::Ui,
    title: &str,
    rules: &[mailfilter_core::RuleExplanation],
    deny: bool,
) {
    ui.label(RichText::new(title).strong());
    if rules.is_empty() {
        ui.label(RichText::new("None.").weak());
    }
    for r in rules {
        let (mark, color) = if !r.enabled {
            ("–", style::GREY)
        } else if r.matched {
            ("✔", if deny { style::RED } else { style::GREEN })
        } else {
            ("✖", style::GREY)
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(mark).color(color));
            let mut name = RichText::new(&r.name).strong();
            if !r.enabled {
                name = name.weak();
            }
            ui.label(name);
            if !r.enabled {
                ui.label(RichText::new("disabled").small().weak());
            } else if r.matched {
                ui.label(RichText::new("matches").small().color(color));
            }
        });
        if r.conditions.is_empty() {
            ui.label(
                RichText::new("      no conditions: matches nothing")
                    .small()
                    .weak(),
            );
        }
        for c in &r.conditions {
            let (mark, color, note) = match c.state {
                CondState::Pass => ("✔", style::GREEN, ""),
                CondState::Fail => ("✖", style::RED, ""),
                CondState::Unavailable => ("?", style::AMBER, "  (text not downloaded)"),
            };
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                ui.label(RichText::new(mark).color(color).small());
                ui.label(
                    RichText::new(format!("{}: {}{note}", c.field, c.values.join(", "))).small(),
                );
            });
        }
    }
}

/// 120146 -> "120,146".
pub(crate) fn fmt_n(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}
