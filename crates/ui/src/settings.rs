//! Policy settings editor.

use std::collections::BTreeMap;

use eframe::egui::{self, RichText};

use crate::rules::{Kind, chip_field};
use crate::{App, style};

const TYPE_PRESETS: [(&str, &str); 4] = [
    ("image/*", "Images"),
    ("application/pdf", "PDFs"),
    ("text/*", "Text files"),
    ("*", "Anything"),
];

fn section(ui: &mut egui::Ui, title: &str, subtitle: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(8.0)
        .inner_margin(14.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(15.0));
            ui.label(RichText::new(subtitle).small().weak());
            ui.add_space(8.0);
            add(ui);
        });
    ui.add_space(10.0);
}

fn excluded_by(entries: &[String], mailbox: &str) -> bool {
    let full = mailbox.to_lowercase();
    let last = full.rsplit('/').next().unwrap_or(&full).to_string();
    entries
        .iter()
        .map(|e| e.trim().to_lowercase())
        .any(|e| e == full || e == last)
}

impl App {
    pub(crate) fn settings_editor(&mut self, ui: &mut egui::Ui) {
        // Mailboxes and their message counts, from the latest preview.
        let mailboxes: BTreeMap<String, usize> = {
            let sh = self.shared.lock().unwrap();
            let mut m = BTreeMap::new();
            if let Some(r) = &sh.report {
                for row in r.rows.iter() {
                    *m.entry(row.mailbox.clone()).or_insert(0) += 1;
                }
            }
            m
        };
        let inputs = &mut self.chip_inputs;
        let s = &mut self.policy.settings;
        let mut changed = false;
        ui.add_space(8.0);
        ui.heading("Settings");
        ui.add_space(10.0);

        section(
            ui,
            "Which mail",
            "Limits that apply before any rule.",
            |ui| {
                ui.label(RichText::new("Hide these mailboxes from Claude").strong());
                if mailboxes.is_empty() {
                    ui.label(
                        RichText::new("Mailboxes appear here once the preview has run.")
                            .small()
                            .weak(),
                    );
                }
                egui::Grid::new("mailboxes")
                    .num_columns(2)
                    .spacing([16.0, 2.0])
                    .show(ui, |ui| {
                        for (mb, n) in &mailboxes {
                            let mut hidden = excluded_by(&s.excluded_mailboxes, mb);
                            if ui.checkbox(&mut hidden, mb.as_str()).changed() {
                                if hidden {
                                    s.excluded_mailboxes.push(mb.clone());
                                } else {
                                    let full = mb.to_lowercase();
                                    let last = full.rsplit('/').next().unwrap_or(&full).to_string();
                                    s.excluded_mailboxes.retain(|e| {
                                        let e = e.trim().to_lowercase();
                                        e != full && e != last
                                    });
                                }
                                changed = true;
                            }
                            ui.label(
                                RichText::new(crate::preview_panel::fmt_n(*n))
                                    .small()
                                    .weak(),
                            );
                            ui.end_row();
                        }
                    });
                ui.add_space(6.0);
                changed |= chip_field(
                    ui,
                    inputs,
                    "settings-mailboxes",
                    "Hidden mailbox names",
                    "Mailbox name (e.g. Spam) or path (e.g. [Gmail]/Spam)",
                    Kind::Mailbox,
                    &mut s.excluded_mailboxes,
                );
                let mut limit = !s.since.trim().is_empty();
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut limit, "Only mail received on or after")
                        .changed()
                    {
                        s.since = if limit {
                            (today() - jiff::Span::new().years(1)).to_string()
                        } else {
                            String::new()
                        };
                        changed = true;
                    }
                    if limit {
                        let mut date: jiff::civil::Date =
                            s.since.trim().parse().unwrap_or_else(|_| today());
                        let before = date;
                        ui.add(
                            egui_extras::DatePickerButton::new(&mut date)
                                .id_salt("since")
                                .calendar_week(false),
                        );
                        if date != before || s.since.trim() != date.to_string() {
                            s.since = date.to_string();
                            changed = true;
                        }
                    }
                });
            },
        );

        section(
            ui,
            "Message text",
            "What Claude gets when it opens a visible email.",
            |ui| {
                changed |= ui
                    .checkbox(&mut s.strip_quoted, "Remove quoted replies")
                    .on_hover_text(
                        "Quoted history often contains mail from people outside your filter.",
                    )
                    .changed();
                ui.horizontal(|ui| {
                    ui.label("Cut the text after");
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut s.max_body_chars)
                                .range(500..=500_000)
                                .speed(100)
                                .suffix(" characters"),
                        )
                        .changed();
                });
            },
        );

        section(
            ui,
            "Attachments",
            "Only ever for emails Claude can see.",
            |ui| {
                changed |= ui
                    .checkbox(
                        &mut s.show_attachment_names,
                        "List attachments (name, type, size)",
                    )
                    .changed();
                changed |= ui
                .checkbox(&mut s.attachment_content, "Let Claude open attachments")
                .on_hover_text("Images are shown to Claude directly; PDFs and other files are handed over as files.")
                .changed();
                if s.attachment_content && !s.show_attachment_names {
                    ui.label(
                        RichText::new("Claude can only open attachments it can see listed.")
                            .small()
                            .color(style::AMBER),
                    );
                }
                ui.add_enabled_ui(s.attachment_content, |ui| {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Types:");
                        for (mime, label) in TYPE_PRESETS {
                            let mut on = s
                                .attachment_types
                                .iter()
                                .any(|t| t.trim().eq_ignore_ascii_case(mime));
                            if ui.checkbox(&mut on, label).changed() {
                                if on {
                                    s.attachment_types.push(mime.to_string());
                                } else {
                                    s.attachment_types
                                        .retain(|t| !t.trim().eq_ignore_ascii_case(mime));
                                }
                                changed = true;
                            }
                        }
                    });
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
                    ui.collapsing("Advanced: exact file types", |ui| {
                        changed |= chip_field(
                            ui,
                            inputs,
                            "settings-types",
                            "Allowed MIME types",
                            "e.g. image/png, text/csv",
                            Kind::MimeType,
                            &mut s.attachment_types,
                        );
                    });
                });
            },
        );
        if changed {
            self.edited();
        }
    }
}

fn today() -> jiff::civil::Date {
    jiff::Zoned::now().date()
}
