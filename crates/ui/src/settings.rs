//! Policy settings editor.

use eframe::egui::{self, RichText};

use crate::App;
use crate::rules::lines_edit;

impl App {
    pub(crate) fn settings_editor(&mut self, ui: &mut egui::Ui) {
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
}
