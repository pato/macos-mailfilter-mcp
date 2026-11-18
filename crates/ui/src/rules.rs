//! Rule list (sidebar) and rule editor.

use eframe::egui::{self, Color32, RichText};
use mailfilter_core::Rule;

use crate::preview_panel::fmt_n;
use crate::{App, Selection, style};

impl App {
    pub(crate) fn rule_list(&mut self, ui: &mut egui::Ui) {
        // Per-rule match counts from the latest preview (when it still lines
        // up with the rule list).
        let counts = {
            let sh = self.shared.lock().unwrap();
            sh.report.clone().filter(|r| {
                r.allow_counts.len() == self.policy.allow.len()
                    && r.deny_counts.len() == self.policy.deny.len()
            })
        };
        ui.add_space(6.0);
        if ui
            .selectable_label(self.selection == Selection::Settings, "⚙ Settings")
            .clicked()
        {
            self.selection = Selection::Settings;
        }
        ui.add_space(10.0);
        let mut changed = false;
        for allow in [true, false] {
            let accent = if allow { style::GREEN } else { style::RED };
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if allow { "Allow" } else { "Deny" })
                        .strong()
                        .color(accent),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("+ Add").on_hover_text("New rule").clicked() {
                        let rules = if allow {
                            &mut self.policy.allow
                        } else {
                            &mut self.policy.deny
                        };
                        rules.push(Rule {
                            name: format!(
                                "{} rule {}",
                                if allow { "Allow" } else { "Deny" },
                                rules.len() + 1
                            ),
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
                    "Claude sees mail matching any of these…"
                } else {
                    "…except mail matching any of these."
                })
                .small()
                .weak(),
            );
            ui.add_space(2.0);
            let rules = if allow {
                &mut self.policy.allow
            } else {
                &mut self.policy.deny
            };
            if rules.is_empty() {
                ui.label(RichText::new("No rules yet.").weak());
            }
            for (i, rule) in rules.iter_mut().enumerate() {
                let sel = if allow {
                    Selection::Allow(i)
                } else {
                    Selection::Deny(i)
                };
                let count = counts
                    .as_ref()
                    .and_then(|r| {
                        if allow {
                            r.allow_counts.get(i)
                        } else {
                            r.deny_counts.get(i)
                        }
                    })
                    .copied();
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    changed |= ui
                        .checkbox(&mut rule.enabled, "")
                        .on_hover_text(if rule.enabled { "Enabled" } else { "Disabled" })
                        .changed();
                    let name = if rule.name.trim().is_empty() {
                        "(unnamed)"
                    } else {
                        rule.name.as_str()
                    };
                    let mut text = RichText::new(name);
                    if !rule.enabled {
                        text = text.weak().strikethrough();
                    } else if !rule.has_conditions() {
                        text = text.color(style::AMBER);
                    }
                    let resp = ui.selectable_label(self.selection == sel, text);
                    if resp.clicked() {
                        self.selection = sel;
                        self.rule_filter = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(n) = count.filter(|_| rule.enabled) {
                            ui.label(RichText::new(fmt_n(n)).small().color(if n > 0 {
                                accent
                            } else {
                                style::GREY
                            }))
                            .on_hover_text(format!(
                                "Matches {} email{}",
                                fmt_n(n),
                                if n == 1 { "" } else { "s" }
                            ));
                        }
                    });
                });
            }
            ui.add_space(14.0);
        }
        if changed {
            self.edited();
        }
    }

    pub(crate) fn rule_editor(&mut self, ui: &mut egui::Ui, allow: bool, i: usize) {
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
}

/// Edit a list of strings as one value per line. Empty lines are kept while
/// editing and dropped on save.
pub(crate) fn lines_edit(
    ui: &mut egui::Ui,
    label: &str,
    hint: &str,
    values: &mut Vec<String>,
) -> bool {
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
