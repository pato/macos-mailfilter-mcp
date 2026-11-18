//! mailfilter-ui: an immediate-mode editor for the mail filter policy, with a
//! live preview of which messages the assistant would be able to see.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

mod preview_panel;
mod rules;
mod settings;
#[cfg(test)]
mod shots;
mod style;

use eframe::egui::{self, RichText};
use mailfilter_core::{Policy, Preview, PreviewReport};

use preview_panel::{ClaudeView, Detail, ListCache, PreviewTab};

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
    /// (scanned, total) of the run in progress.
    progress: (usize, usize),
    report: Option<Arc<PreviewReport>>,
    /// The policy `report` was computed for.
    policy: Option<Policy>,
    /// Report for the saved policy, to show what unsaved edits change.
    saved: Option<(Policy, Arc<PreviewReport>)>,
    error: Option<String>,
}

struct App {
    path: PathBuf,
    policy: Policy,
    saved: Policy,
    selection: Selection,
    /// Toast: (message, is_error, shown at).
    status: Option<(String, bool, Instant)>,

    preview: Arc<Mutex<Option<Preview>>>,
    shared: Arc<Mutex<PreviewShared>>,
    cancel: Arc<AtomicBool>,
    auto_preview: bool,
    last_edit: Option<Instant>,
    filter_text: String,
    preview_tab: PreviewTab,
    /// Restrict the preview to the selected rule's matches.
    rule_filter: bool,
    selected_row: Option<i64>,
    detail: Option<Detail>,
    claude_view: Option<ClaudeView>,
    list_cache: Option<ListCache>,
    /// Pending text in each rule field's "add" input.
    chip_inputs: std::collections::HashMap<String, String>,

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
            Err(e) => (
                Policy::default(),
                Some((format!("{e:#}"), true, Instant::now())),
            ),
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
            preview_tab: PreviewTab::Visible,
            rule_filter: true,
            selected_row: None,
            detail: None,
            claude_view: None,
            list_cache: None,
            chip_inputs: Default::default(),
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
                self.notify("Saved. The MCP server picks up changes immediately.", false);
            }
            Err(e) => self.notify(format!("Not saved: {e:#}"), true),
        }
    }

    fn revert(&mut self) {
        if self.load_from_disk() {
            self.notify("Reverted to the saved file.", false);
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
                self.notify(format!("{e:#}"), true);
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
            self.notify(
                "Reloaded: the policy file was changed outside the editor.",
                false,
            );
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

    pub(crate) fn notify(&mut self, msg: impl Into<String>, error: bool) {
        self.status = Some((msg.into(), error, Instant::now()));
    }

    fn edited(&mut self) {
        self.last_edit = Some(Instant::now());
    }

    /// Whether the shown preview matches the current draft (and, with
    /// unsaved edits, the saved policy too).
    fn preview_current(&self) -> bool {
        let s = self.shared.lock().unwrap();
        let draft = self.normalized();
        s.policy.as_ref() == Some(&draft)
            && (draft == self.saved || s.saved.as_ref().is_some_and(|(p, _)| *p == self.saved))
    }

    fn start_preview(&mut self, ctx: &egui::Context) {
        if self.shared.lock().unwrap().running {
            // Restart with the new policy once the current run stops.
            self.cancel.store(true, Ordering::Relaxed);
            return;
        }
        self.last_edit = None;
        if self.preview_current() {
            return;
        }
        let draft = self.normalized();
        let saved = self.saved.clone();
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
            let pv = guard.as_mut().unwrap();
            let progress = |done, total| {
                shared.lock().unwrap().progress = (done, total);
                ctx.request_repaint();
            };
            let finish = |result: anyhow::Result<PreviewReport>, policy: Policy, is_draft: bool| {
                let mut s = shared.lock().unwrap();
                match result {
                    Ok(r) if r.cancelled => false,
                    Ok(r) => {
                        let r = Arc::new(r);
                        if is_draft {
                            if policy == saved {
                                s.saved = Some((policy.clone(), r.clone()));
                            }
                            s.report = Some(r);
                            s.policy = Some(policy);
                        } else {
                            s.saved = Some((policy, r));
                        }
                        true
                    }
                    Err(e) => {
                        s.error = Some(format!("{e:#}"));
                        false
                    }
                }
            };
            let ok = finish(pv.run(&draft, &cancel, &progress), draft.clone(), true);
            let need_saved = ok
                && draft != saved
                && shared
                    .lock()
                    .unwrap()
                    .saved
                    .as_ref()
                    .is_none_or(|(p, _)| *p != saved);
            if need_saved {
                finish(pv.run(&saved, &cancel, &progress), saved.clone(), false);
            }
            shared.lock().unwrap().running = false;
            ctx.request_repaint();
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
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
        self.shortcuts(&ctx);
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
            let running = self.shared.lock().unwrap().running;
            if self.last_edit.is_none() && !running && !self.preview_current() {
                // A cancelled run (because of an edit) needs a restart.
                self.start_preview(&ctx);
            }
        }

        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::left("rules")
            .resizable(true)
            .default_size(250.0)
            .min_size(200.0)
            .show(ui, |ui| self.rule_list(ui));
        self.update_detail();
        egui::Panel::bottom("preview")
            .resizable(true)
            .default_size(340.0)
            .min_size(160.0)
            .show(ui, |ui| self.preview_panel(ui, &ctx));
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.selection {
                Selection::Settings => {
                    if self.policy.allow.is_empty() {
                        self.get_started(ui);
                    }
                    self.settings_editor(ui)
                }
                Selection::Allow(i) => self.rule_editor(ui, true, i),
                Selection::Deny(i) => self.rule_editor(ui, false, i),
            });
        });
        self.claude_window(&ctx);
        self.toast(&ctx);
        let now = ctx.input(|i| i.time);
        self.undoer.feed_state(now, &self.policy);
    }
}

impl App {
    /// Transient message in the top-right corner; info fades after a few
    /// seconds, errors stay until dismissed.
    fn toast(&mut self, ctx: &egui::Context) {
        let Some((msg, err, at)) = &self.status else {
            return;
        };
        let age = at.elapsed().as_secs_f32();
        let life = 4.0;
        if !*err && age > life {
            self.status = None;
            return;
        }
        let alpha = if *err {
            1.0
        } else {
            (life - age).clamp(0.0, 1.0)
        };
        let (color, msg, err) = (
            if *err { style::RED } else { style::GREEN },
            msg.clone(),
            *err,
        );
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("toast"))
            .anchor(egui::Align2::RIGHT_TOP, [-16.0, 52.0])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.set_opacity(alpha);
                egui::Frame::popup(ui.style())
                    .stroke(egui::Stroke::new(1.0, color))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(RichText::new(&msg).color(color)).wrap());
                            if err && ui.small_button("Dismiss").clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });
        if dismiss {
            self.status = None;
        }
        if !err {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    /// Shortcuts that act on the selection when no text field has focus.
    fn shortcuts(&mut self, ctx: &egui::Context) {
        let new_rule = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::N);
        if ctx.input_mut(|i| i.consume_shortcut(&new_rule)) {
            self.policy.allow.push(mailfilter_core::Rule {
                name: format!("Allow rule {}", self.policy.allow.len() + 1),
                ..Default::default()
            });
            self.selection = Selection::Allow(self.policy.allow.len() - 1);
            self.edited();
        }
        let delete = ctx.memory(|m| m.focused().is_none())
            && ctx
                .input(|i| i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace));
        if delete {
            let removed = match self.selection {
                Selection::Allow(i) if i < self.policy.allow.len() => {
                    Some(self.policy.allow.remove(i))
                }
                Selection::Deny(i) if i < self.policy.deny.len() => {
                    Some(self.policy.deny.remove(i))
                }
                _ => None,
            };
            if let Some(r) = removed {
                self.selection = Selection::Settings;
                self.notify(format!("Deleted rule “{}”. Undo with ⌘Z.", r.name), false);
                self.edited();
            }
        }
    }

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
                ui.label(RichText::new("● unsaved changes").color(style::AMBER));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("Reveal")
                    .on_hover_text("Show the policy file in Finder")
                    .clicked()
                {
                    let target = if self.path.exists() {
                        self.path.clone()
                    } else {
                        self.path.parent().map(PathBuf::from).unwrap_or_default()
                    };
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(target)
                        .spawn();
                }
                let name = self
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.label(RichText::new(name).weak())
                    .on_hover_text(self.path.display().to_string());
            });
        });
        if self.disk_conflict {
            let warn = style::AMBER;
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
        // With no allow rules at all, the get-started card says it better.
        let warnings = if self.policy.allow.is_empty() {
            vec![]
        } else {
            self.normalized().warnings()
        };
        for w in warnings {
            ui.label(RichText::new(format!("⚠ {w}")).color(style::AMBER));
        }
        ui.add_space(4.0);
    }
}
