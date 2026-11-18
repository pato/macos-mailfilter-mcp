//! mailfilter-ui: an immediate-mode editor for the mail filter policy, with a
//! live preview of which messages the assistant would be able to see.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

mod devshot;

use eframe::egui::{self, Color32, RichText};
use mailfilter_core::preview::PreviewReport;
use mailfilter_core::{Policy, Preview, Rule, Verdict};

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(500);

fn main() -> eframe::Result {
    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(Policy::default_path);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([760.0, 480.0])
            .with_title("Mail Filter"),
        ..Default::default()
    };
    eframe::run_native(
        "Mail Filter",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(path)))),
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Selection {
    Allow(usize),
    Deny(usize),
    Settings,
}

#[derive(Default)]
struct PreviewShared {
    running: bool,
    report: Option<PreviewReport>,
    /// The policy the current/last report was computed for.
    policy: Option<Policy>,
    error: Option<String>,
}

struct App {
    path: PathBuf,
    policy: Policy,
    saved: Policy,
    selection: Selection,
    status: Option<(String, bool)>, // (message, is_error)

    preview: Arc<Mutex<Option<Preview>>>,
    shared: Arc<Mutex<PreviewShared>>,
    cancel: Arc<AtomicBool>,
    auto_preview: bool,
    last_edit: Option<Instant>,
    filter_text: String,
    devshot: Option<devshot::DevShot>,

    /// Modification time of the policy file when we last loaded or saved it.
    file_mtime: Option<SystemTime>,
    last_disk_check: Instant,
    /// The file changed on disk while we have unsaved edits.
    disk_conflict: bool,
    confirm_close: bool,
    allow_close: bool,
    undoer: egui::util::undoer::Undoer<Policy>,
    title: String,
}

fn mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl App {
    fn new(path: PathBuf) -> Self {
        let (policy, status) = match Policy::load(&path) {
            Ok(p) => (p, None),
            Err(e) => (Policy::default(), Some((format!("{e:#}"), true))),
        };
        let mut saved = policy.clone();
        saved.normalize();
        let mut app = Self {
            path,
            policy,
            saved,
            selection: Selection::Settings,
            status,
            preview: Arc::new(Mutex::new(None)),
            shared: Arc::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            auto_preview: true,
            last_edit: Some(Instant::now() - PREVIEW_DEBOUNCE),
            filter_text: String::new(),
            devshot: devshot::DevShot::from_env(),
            file_mtime: None,
            last_disk_check: Instant::now(),
            disk_conflict: false,
            confirm_close: false,
            allow_close: false,
            undoer: egui::util::undoer::Undoer::default(),
            title: String::new(),
        };
        app.file_mtime = mtime(&app.path);
        if !app.policy.allow.is_empty() {
            app.selection = Selection::Allow(0);
        }
        match std::env::var("MAILFILTER_UI_SHOT_VIEW").as_deref() {
            Ok("settings") => app.selection = Selection::Settings,
            Ok(v) if v.starts_with("deny:") => {
                app.selection = Selection::Deny(v[5..].parse().unwrap_or(0))
            }
            Ok(v) if v.starts_with("allow:") => {
                app.selection = Selection::Allow(v[6..].parse().unwrap_or(0))
            }
            _ => {}
        }
        app
    }

    fn normalized(&self) -> Policy {
        let mut p = self.policy.clone();
        p.normalize();
        p
    }

    fn dirty(&self) -> bool {
        self.normalized() != self.saved
    }

    fn save(&mut self) {
        let mut p = self.policy.clone();
        match p.save(&self.path) {
            Ok(()) => {
                self.saved = p;
                self.file_mtime = mtime(&self.path);
                self.disk_conflict = false;
                self.status = Some((
                    "Saved. The MCP server picks up changes immediately.".into(),
                    false,
                ));
            }
            Err(e) => self.status = Some((format!("Not saved: {e:#}"), true)),
        }
    }

    fn revert(&mut self) {
        if self.load_from_disk() {
            self.status = Some(("Reverted to the saved file.".into(), false));
        }
    }

    /// Replace the editor contents with the file on disk. Keeps the selection
    /// when it still exists.
    fn load_from_disk(&mut self) -> bool {
        match Policy::load(&self.path) {
            Ok(p) => {
                self.undoer.add_undo(&self.policy);
                self.policy = p;
                self.saved = self.normalized();
                self.file_mtime = mtime(&self.path);
                self.disk_conflict = false;
                let valid = match self.selection {
                    Selection::Allow(i) => i < self.policy.allow.len(),
                    Selection::Deny(i) => i < self.policy.deny.len(),
                    Selection::Settings => true,
                };
                if !valid {
                    self.selection = Selection::Settings;
                }
                self.edited();
                true
            }
            Err(e) => {
                self.status = Some((format!("{e:#}"), true));
                false
            }
        }
    }

    /// Notice edits made to the policy file by something else.
    fn check_disk(&mut self) {
        if self.last_disk_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_disk_check = Instant::now();
        let now = mtime(&self.path);
        if now == self.file_mtime || self.disk_conflict {
            return;
        }
        if self.dirty() {
            self.disk_conflict = true;
        } else if self.load_from_disk() {
            self.status = Some((
                "Reloaded: the policy file was changed outside the editor.".into(),
                false,
            ));
        }
    }

    fn undo(&mut self) {
        if let Some(p) = self.undoer.undo(&self.policy) {
            self.policy = p.clone();
            self.edited();
        }
    }

    fn redo(&mut self) {
        if let Some(p) = self.undoer.redo(&self.policy) {
            self.policy = p.clone();
            self.edited();
        }
    }

    /// Unsaved-changes prompt when the window is closed, and the conflict
    /// banner's companion modal.
    fn handle_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && self.dirty() && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm_close = true;
        }
        if !self.confirm_close {
            return;
        }
        let mut choice = None;
        egui::Modal::new(egui::Id::unique("confirm_close")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading("Save changes before closing?");
            ui.add_space(4.0);
            ui.label("Your unsaved changes to the filter will be lost.");
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    choice = Some(1);
                }
                if ui.button("Don't Save").clicked() {
                    choice = Some(2);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        choice = Some(0);
                    }
                });
            });
        });
        match choice {
            Some(1) => {
                self.save();
                if !self.dirty() {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                self.confirm_close = false;
            }
            Some(2) => {
                self.allow_close = true;
                self.confirm_close = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Some(_) => self.confirm_close = false,
            None => {}
        }
    }

    fn edited(&mut self) {
        self.last_edit = Some(Instant::now());
    }

    fn start_preview(&mut self, ctx: &egui::Context) {
        let policy = self.normalized();
        {
            let s = self.shared.lock().unwrap();
            if s.running || s.policy.as_ref() == Some(&policy) {
                if s.running {
                    // Restart with the new policy once the current run stops.
                    self.cancel.store(true, Ordering::Relaxed);
                }
                return;
            }
        }
        self.last_edit = None;
        self.cancel = Arc::new(AtomicBool::new(false));
        let (cancel, shared, preview, ctx) = (
            self.cancel.clone(),
            self.shared.clone(),
            self.preview.clone(),
            ctx.clone(),
        );
        {
            let mut s = shared.lock().unwrap();
            s.running = true;
            s.policy = Some(policy.clone());
            s.error = None;
        }
        std::thread::spawn(move || {
            let mut guard = preview.lock().unwrap();
            if guard.is_none() {
                match Preview::open() {
                    Ok(p) => *guard = Some(p),
                    Err(e) => {
                        let mut s = shared.lock().unwrap();
                        s.error = Some(format!("{e:#}"));
                        s.running = false;
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let progress = |r: &PreviewReport| {
                shared.lock().unwrap().report = Some(r.clone());
                ctx.request_repaint();
            };
            let result = guard.as_mut().unwrap().run(&policy, &cancel, &progress);
            let mut s = shared.lock().unwrap();
            s.running = false;
            match result {
                Ok(r) => {
                    if r.cancelled {
                        s.policy = None; // force a re-run
                    }
                    s.report = Some(r);
                }
                Err(e) => s.error = Some(format!("{e:#}")),
            }
            ctx.request_repaint();
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(d) = &mut self.devshot {
            d.tick(&ctx);
        }
        if ctx.input_mut(|i| {
            i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND,
                egui::Key::S,
            ))
        }) {
            self.save();
        }
        // App-level undo when no text field is focused (text fields keep
        // their own undo while editing).
        if ctx.memory(|m| m.focused().is_none()) {
            let redo = egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::Z,
            );
            let undo = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Z);
            if ctx.input_mut(|i| i.consume_shortcut(&redo)) {
                self.redo();
            } else if ctx.input_mut(|i| i.consume_shortcut(&undo)) {
                self.undo();
            }
        }
        self.check_disk();
        self.handle_close(&ctx);
        let title = format!(
            "{}{} — Mail Filter",
            if self.dirty() { "● " } else { "" },
            self.path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        );
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        // Debounced auto-preview.
        if self.auto_preview {
            if let Some(t) = self.last_edit {
                let wait = PREVIEW_DEBOUNCE.saturating_sub(t.elapsed());
                if wait.is_zero() {
                    self.start_preview(&ctx);
                } else {
                    ctx.request_repaint_after(wait);
                }
            }
            if self.last_edit.is_none() && !self.shared.lock().unwrap().running {
                // A cancelled run (because of an edit) needs a restart.
                let stale = self.shared.lock().unwrap().policy.as_ref() != Some(&self.normalized());
                if stale {
                    self.start_preview(&ctx);
                }
            }
        }

        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::left("rules")
            .resizable(true)
            .default_size(250.0)
            .min_size(200.0)
            .show(ui, |ui| self.rule_list(ui));
        egui::Panel::bottom("preview")
            .resizable(true)
            .default_size(300.0)
            .min_size(140.0)
            .show(ui, |ui| self.preview_panel(ui, &ctx));
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.selection {
                Selection::Settings => self.settings_editor(ui),
                Selection::Allow(i) => self.rule_editor(ui, true, i),
                Selection::Deny(i) => self.rule_editor(ui, false, i),
            });
        });
        let now = ctx.input(|i| i.time);
        self.undoer.feed_state(now, &self.policy);
    }
}

impl App {
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.heading("Mail Filter");
            ui.separator();
            let dirty = self.dirty();
            if ui
                .add_enabled(dirty, egui::Button::new("Save"))
                .on_hover_text("⌘S")
                .clicked()
            {
                self.save();
            }
            if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
                self.revert();
            }
            ui.separator();
            if ui
                .add_enabled(
                    self.undoer.has_undo(&self.policy),
                    egui::Button::new("Undo"),
                )
                .on_hover_text("⌘Z")
                .clicked()
            {
                self.undo();
            }
            if ui
                .add_enabled(
                    self.undoer.has_redo(&self.policy),
                    egui::Button::new("Redo"),
                )
                .on_hover_text("⇧⌘Z")
                .clicked()
            {
                self.redo();
            }
            if dirty {
                ui.label(RichText::new("● unsaved changes").color(Color32::from_rgb(230, 160, 40)));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(self.path.display().to_string())
                        .small()
                        .weak(),
                );
            });
        });
        if self.disk_conflict {
            let warn = Color32::from_rgb(230, 160, 40);
            ui.horizontal(|ui| {
                ui.label(RichText::new("⚠ The policy file was changed outside the editor while you have unsaved edits.").color(warn));
                if ui.button("Load file (discard my edits)").clicked() {
                    self.load_from_disk();
                }
                if ui.button("Keep my edits").on_hover_text("Saving will overwrite the file.").clicked() {
                    self.disk_conflict = false;
                    self.file_mtime = mtime(&self.path);
                }
            });
        }
        if let Some((msg, err)) = &self.status {
            let color = if *err {
                Color32::from_rgb(220, 70, 70)
            } else {
                Color32::from_rgb(90, 170, 90)
            };
            ui.label(RichText::new(msg).color(color));
        }
        for w in self.normalized().warnings() {
            ui.label(RichText::new(format!("⚠ {w}")).color(Color32::from_rgb(230, 160, 40)));
        }
        ui.add_space(4.0);
    }

    fn rule_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        if ui
            .selectable_label(self.selection == Selection::Settings, "⚙ Settings")
            .clicked()
        {
            self.selection = Selection::Settings;
        }
        ui.add_space(8.0);
        let mut changed = false;
        for allow in [true, false] {
            ui.horizontal(|ui| {
                ui.strong(if allow { "Allow rules" } else { "Deny rules" });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("＋ Add").clicked() {
                        let rules = if allow {
                            &mut self.policy.allow
                        } else {
                            &mut self.policy.deny
                        };
                        rules.push(Rule {
                            name: format!("Rule {}", rules.len() + 1),
                            ..Default::default()
                        });
                        let i = rules.len() - 1;
                        self.selection = if allow {
                            Selection::Allow(i)
                        } else {
                            Selection::Deny(i)
                        };
                        changed = true;
                    }
                });
            });
            ui.label(
                RichText::new(if allow {
                    "Mail matching any of these is visible…"
                } else {
                    "…unless it matches any of these."
                })
                .small()
                .weak(),
            );
            let rules = if allow {
                &mut self.policy.allow
            } else {
                &mut self.policy.deny
            };
            if rules.is_empty() {
                ui.label(RichText::new("  (none)").weak());
            }
            for (i, rule) in rules.iter_mut().enumerate() {
                let sel = if allow {
                    Selection::Allow(i)
                } else {
                    Selection::Deny(i)
                };
                ui.horizontal(|ui| {
                    changed |= ui.checkbox(&mut rule.enabled, "").changed();
                    let mut text = RichText::new(if rule.name.trim().is_empty() {
                        "(unnamed)"
                    } else {
                        &rule.name
                    });
                    if !rule.enabled {
                        text = text.weak().strikethrough();
                    }
                    if ui.selectable_label(self.selection == sel, text).clicked() {
                        self.selection = sel;
                    }
                });
            }
            ui.add_space(10.0);
        }
        if changed {
            self.edited();
        }
    }

    fn rule_editor(&mut self, ui: &mut egui::Ui, allow: bool, i: usize) {
        let rules = if allow {
            &mut self.policy.allow
        } else {
            &mut self.policy.deny
        };
        let Some(rule) = rules.get_mut(i) else {
            self.selection = Selection::Settings;
            return;
        };
        let mut changed = false;
        let mut delete = false;
        let mut duplicate = false;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(if allow { "Allow rule" } else { "Deny rule" });
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut rule.name)
                        .desired_width(260.0)
                        .hint_text("Name"),
                )
                .changed();
            changed |= ui.checkbox(&mut rule.enabled, "Enabled").changed();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                delete = ui.button("🗑 Delete").clicked();
                duplicate = ui.button("Duplicate").clicked();
            });
        });
        ui.label(
            RichText::new("Every filled-in field must match. Within a field, one line per value; any line may match.")
                .weak(),
        );
        ui.add_space(8.0);
        let addr_hint = "One per line: bob@acme.com, *@acme.com, or acme.com (domain + subdomains)";
        changed |= lines_edit(ui, "From (sender)", addr_hint, &mut rule.from);
        changed |= lines_edit(ui, "To / Cc (recipient)", addr_hint, &mut rule.to);
        changed |= lines_edit(
            ui,
            "Subject contains",
            "One phrase per line, case-insensitive",
            &mut rule.subject_contains,
        );
        changed |= lines_edit(
            ui,
            "Text contains",
            "One phrase per line, case-insensitive. Requires reading the message body.",
            &mut rule.body_contains,
        );
        if !rule.has_conditions() {
            ui.label(
                RichText::new("This rule has no conditions yet, so it matches nothing.")
                    .color(Color32::from_rgb(230, 160, 40)),
            );
        }
        if duplicate {
            let mut copy = rule.clone();
            copy.name = format!("{} copy", copy.name);
            rules.insert(i + 1, copy);
            self.selection = if allow {
                Selection::Allow(i + 1)
            } else {
                Selection::Deny(i + 1)
            };
            changed = true;
        }
        if delete {
            rules.remove(i);
            self.selection = match (allow, i.checked_sub(1).or((!rules.is_empty()).then_some(0))) {
                (true, Some(j)) => Selection::Allow(j),
                (false, Some(j)) => Selection::Deny(j),
                _ => Selection::Settings,
            };
            changed = true;
        }
        if changed {
            self.edited();
        }
    }

    fn settings_editor(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.policy.settings;
        let mut changed = false;
        ui.add_space(6.0);
        ui.heading("Settings");
        ui.add_space(8.0);
        changed |= lines_edit(
            ui,
            "Excluded mailboxes",
            "Never visible. Mailbox name (e.g. Spam) or full path (e.g. [Gmail]/Spam)",
            &mut s.excluded_mailboxes,
        );
        ui.label(RichText::new("Only mail received on or after").strong());
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut s.since)
                    .hint_text("YYYY-MM-DD (empty = no limit)")
                    .desired_width(200.0),
            )
            .changed();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Max body length").strong());
            changed |= ui
                .add(
                    egui::DragValue::new(&mut s.max_body_chars)
                        .range(500..=500_000)
                        .speed(100)
                        .suffix(" chars"),
                )
                .changed();
        });
        ui.add_space(6.0);
        changed |= ui
            .checkbox(&mut s.strip_quoted, "Remove quoted replies")
            .on_hover_text("Quoted history often contains mail from people outside your filter.")
            .changed();
        changed |= ui
            .checkbox(
                &mut s.show_attachment_names,
                "List attachments (name, type, size)",
            )
            .changed();
        ui.add_space(10.0);
        ui.label(RichText::new("Attachment contents").strong());
        changed |= ui
            .checkbox(
                &mut s.attachment_content,
                "Allow Claude to open attachments of visible emails",
            )
            .on_hover_text("Images are shown to Claude directly; PDFs and other files are handed over as files.")
            .changed();
        ui.add_enabled_ui(s.attachment_content, |ui| {
            ui.horizontal(|ui| {
                ui.label("Up to");
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut s.max_attachment_mb)
                            .range(1..=100)
                            .suffix(" MB"),
                    )
                    .changed();
                ui.label("per file");
            });
            ui.add_space(4.0);
            changed |= lines_edit(
                ui,
                "Allowed file types",
                "One MIME type per line: image/*, application/pdf, text/plain, or * for any",
                &mut s.attachment_types,
            );
        });
        if changed {
            self.edited();
        }
    }

    fn preview_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (running, report, error) = {
            let s = self.shared.lock().unwrap();
            (s.running, s.report.clone(), s.error.clone())
        };
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.strong("Preview: what Claude can see");
            ui.checkbox(&mut self.auto_preview, "Auto");
            if ui.add_enabled(!running, egui::Button::new("Run")).clicked() {
                self.shared.lock().unwrap().policy = None;
                self.start_preview(ctx);
            }
            if running && ui.button("Stop").clicked() {
                self.cancel.store(true, Ordering::Relaxed);
                self.auto_preview = false;
            }
            if self.dirty() {
                ui.label(RichText::new("(previewing unsaved changes)").weak());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter_text)
                        .hint_text("Filter list…")
                        .desired_width(180.0),
                );
            });
        });
        if let Some(e) = error {
            ui.label(RichText::new(format!(
                "{e}\nGrant Full Disk Access to this app (or the terminal running it) in System Settings › Privacy & Security."
            )).color(Color32::from_rgb(220, 70, 70)));
            return;
        }
        let Some(r) = report else {
            ui.label(RichText::new("Reading your mail index…").weak());
            return;
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("{} visible", r.visible))
                    .strong()
                    .color(Color32::from_rgb(90, 170, 90)),
            );
            ui.label(format!(
                "· {} blocked by deny rules · {} messages total",
                r.denied, r.total
            ));
            if r.body_reads > 0 {
                ui.label(RichText::new(format!("· {} bodies read", r.body_reads)).weak());
            }
            if running && r.total > 0 {
                ui.add(
                    egui::ProgressBar::new(r.scanned as f32 / r.total as f32)
                        .desired_width(160.0)
                        .show_percentage(),
                );
            }
        });
        ui.separator();

        let q = self.filter_text.to_lowercase();
        let rows: Vec<_> = r
            .rows
            .iter()
            .filter(|row| {
                q.is_empty()
                    || row.from.to_lowercase().contains(&q)
                    || row.subject.to_lowercase().contains(&q)
            })
            .collect();
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let policy = &self.policy;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for row in &rows[range] {
                    ui.horizontal(|ui| {
                        let (label, color) = match row.verdict {
                            Verdict::Allowed(i) => (
                                policy
                                    .allow
                                    .get(i)
                                    .map_or("allowed".into(), |r| r.name.clone()),
                                Color32::from_rgb(90, 170, 90),
                            ),
                            Verdict::Denied(i) => (
                                format!(
                                    "✖ {}",
                                    policy.deny.get(i).map_or("denied", |r| r.name.as_str())
                                ),
                                Color32::from_rgb(220, 70, 70),
                            ),
                            _ => (String::new(), Color32::GRAY),
                        };
                        fixed(ui, 130.0, RichText::new(&row.date).monospace().small());
                        fixed(ui, 130.0, RichText::new(label).color(color).small());
                        fixed(ui, 240.0, RichText::new(&row.from));
                        ui.add(egui::Label::new(&row.subject).truncate());
                    });
                }
            });
        if r.rows.len() < r.visible + r.denied {
            ui.label(
                RichText::new(format!("Showing the newest {} matches.", r.rows.len()))
                    .small()
                    .weak(),
            );
        }
    }
}

fn fixed(ui: &mut egui::Ui, width: f32, text: RichText) {
    ui.add_sized(
        [width, ui.available_height()],
        egui::Label::new(text).truncate(),
    );
}

/// Edit a list of strings as one value per line. Empty lines are kept while
/// editing and dropped on save.
fn lines_edit(ui: &mut egui::Ui, label: &str, hint: &str, values: &mut Vec<String>) -> bool {
    ui.label(RichText::new(label).strong());
    let mut text = values.join("\n");
    let changed = ui
        .add(
            egui::TextEdit::multiline(&mut text)
                .hint_text(hint)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .font(egui::TextStyle::Monospace),
        )
        .changed();
    if changed {
        *values = if text.is_empty() {
            vec![]
        } else {
            text.split('\n').map(String::from).collect()
        };
    }
    ui.add_space(8.0);
    changed
}
