//! Rule list (sidebar) and rule editor.

use eframe::egui::{self, RichText};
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
        let key = format!("{}{i}", if allow { "a" } else { "d" });
        let rules = if allow {
            &mut self.policy.allow
        } else {
            &mut self.policy.deny
        };
        let Some(rule) = rules.get_mut(i) else {
            self.selection = Selection::Settings;
            return;
        };
        let accent = if allow { style::GREEN } else { style::RED };
        let mut changed = false;
        let mut delete = false;
        let mut duplicate = false;
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            egui::Frame::new()
                .fill(accent.gamma_multiply(0.2))
                .corner_radius(4.0)
                .inner_margin(egui::vec2(6.0, 2.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(if allow { "ALLOW" } else { "DENY" })
                            .small()
                            .strong()
                            .color(accent),
                    );
                });
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut rule.name)
                        .font(egui::TextStyle::Heading)
                        .desired_width(300.0)
                        .hint_text("Rule name"),
                )
                .changed();
            changed |= ui.checkbox(&mut rule.enabled, "Enabled").changed();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                delete = ui
                    .button("🗑 Delete")
                    .on_hover_text("Delete this rule (undo with ⌘Z)")
                    .clicked();
                duplicate = ui.button("Duplicate").clicked();
            });
        });
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .corner_radius(6.0)
            .inner_margin(10.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(summarize(rule, allow)).size(14.5));
            });
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Every filled-in field must match; within a field, any one value is enough.",
            )
            .small()
            .weak(),
        );
        ui.add_space(10.0);
        let inputs = &mut self.chip_inputs;
        changed |= chip_field(
            ui,
            inputs,
            &format!("{key}from"),
            "From",
            "Sender address or domain",
            Kind::Address,
            &mut rule.from,
        );
        changed |= chip_field(
            ui,
            inputs,
            &format!("{key}to"),
            "To / Cc",
            "Recipient address or domain",
            Kind::Address,
            &mut rule.to,
        );
        changed |= chip_field(
            ui,
            inputs,
            &format!("{key}subj"),
            "Subject contains",
            "Word or phrase",
            Kind::Phrase,
            &mut rule.subject_contains,
        );
        changed |= chip_field(
            ui,
            inputs,
            &format!("{key}text"),
            "Text contains",
            "Word or phrase in the message text",
            Kind::Phrase,
            &mut rule.body_contains,
        );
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
            self.notify("Rule deleted. Undo with ⌘Z.", false);
            changed = true;
        }
        if changed {
            self.edited();
        }
    }
}

impl App {
    /// First-run card: shown while there are no allow rules.
    pub(crate) fn get_started(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        let mut create: Option<(String, Rule)> = None;
        egui::Frame::new()
            .fill(style::GREEN.gamma_multiply(0.08))
            .stroke(egui::Stroke::new(1.0, style::GREEN.gamma_multiply(0.5)))
            .corner_radius(8.0)
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Claude can't see any of your mail yet").strong().size(16.0));
                ui.label("Add a first rule. You can refine it afterwards, and nothing changes until you save.");
                ui.add_space(10.0);
                let inputs = &mut self.chip_inputs;
                egui::Grid::new("get_started").num_columns(3).spacing([10.0, 8.0]).show(ui, |ui| {
                    for (key, label, hint) in [
                        ("start-from", "Mail from", "acme.com or bob@acme.com"),
                        ("start-subject", "Subject contains", "e.g. Invoice"),
                        ("start-text", "Text contains", "e.g. Project Phoenix"),
                    ] {
                        ui.label(label);
                        let v = inputs.entry(key.to_string()).or_default();
                        let resp = ui.add_sized([300.0, 24.0], egui::TextEdit::singleline(v).hint_text(hint));
                        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let go = ui.add_enabled(!v.trim().is_empty(), egui::Button::new("Allow")).clicked();
                        if (go || enter) && !v.trim().is_empty() {
                            let value = v.trim().to_string();
                            let mut rule = Rule { name: format!("{label} {value}"), ..Default::default() };
                            match key {
                                "start-from" => rule.from = vec![value],
                                "start-subject" => rule.subject_contains = vec![value],
                                _ => rule.body_contains = vec![value],
                            }
                            create = Some((key.to_string(), rule));
                        }
                        ui.end_row();
                    }
                });
            });
        if let Some((key, rule)) = create {
            self.chip_inputs.remove(&key);
            self.policy.allow.push(rule);
            self.selection = Selection::Allow(self.policy.allow.len() - 1);
            self.edited();
        }
        ui.add_space(12.0);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Address,
    Phrase,
    Mailbox,
    MimeType,
}

/// One rule field as chips plus an input. Returns whether it changed.
pub(crate) fn chip_field(
    ui: &mut egui::Ui,
    inputs: &mut std::collections::HashMap<String, String>,
    key: &str,
    label: &str,
    hint: &str,
    kind: Kind,
    values: &mut Vec<String>,
) -> bool {
    let mut changed = false;
    // Drop blank entries left over from older files or the text editor.
    if values.iter().any(|v| v.trim().is_empty()) {
        values.retain(|v| !v.trim().is_empty());
    }
    egui::Frame::new()
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(6.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).strong());
                if values.is_empty() {
                    ui.label(RichText::new("any").small().weak());
                }
            });
            let mut remove = None;
            if !values.is_empty() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for (i, v) in values.iter().enumerate() {
                        let (meaning, warning) = describe(kind, v);
                        let border = if warning.is_some() { style::AMBER } else { ui.visuals().widgets.inactive.bg_stroke.color };
                        egui::Frame::new()
                            .fill(ui.visuals().widgets.inactive.weak_bg_fill)
                            .stroke(egui::Stroke::new(1.0, border))
                            .corner_radius(12.0)
                            .inner_margin(egui::vec2(10.0, 3.0))
                            .show(ui, |ui| ui.horizontal(|ui| {
                                // A chip never wraps internally; the row wraps between chips.
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let text = ui
                                    .add(egui::Label::new(RichText::new(v).monospace()).sense(egui::Sense::click()))
                                    .on_hover_text(format!("{meaning}{}\nClick to edit.", warning.as_deref().map(|w| format!("\n⚠ {w}")).unwrap_or_default()));
                                if text.clicked() {
                                    remove = Some((i, true));
                                }
                                ui.label(RichText::new(&meaning).small().weak());
                                if ui.small_button("×").on_hover_text("Remove").clicked() {
                                    remove = Some((i, false));
                                }
                            }));
                    }
                });
            }
            for v in values.iter() {
                if let (_, Some(w)) = describe(kind, v) {
                    ui.label(RichText::new(format!("⚠ {v}: {w}")).small().color(style::AMBER));
                }
            }
            if let Some((i, edit)) = remove {
                let v = values.remove(i);
                if edit {
                    inputs.insert(key.to_string(), v);
                }
                changed = true;
            }
            ui.add_space(4.0);
            let input = inputs.entry(key.to_string()).or_default();
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(input)
                        .hint_text(format!("{hint} — Enter to add"))
                        .desired_width((ui.available_width() - 60.0).max(120.0)),
                );
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let add = ui.add_enabled(!input.trim().is_empty(), egui::Button::new("Add")).clicked();
                if (enter || add) && !input.trim().is_empty() {
                    for part in input.split([',', ';', '\n']).map(str::trim).filter(|p| !p.is_empty()) {
                        if !values.iter().any(|v| v.eq_ignore_ascii_case(part)) {
                            values.push(part.to_string());
                        }
                    }
                    input.clear();
                    changed = true;
                    if enter {
                        resp.request_focus();
                    }
                }
            });
            if let Kind::Address = kind
                && values.is_empty()
                && input.trim().is_empty()
            {
                ui.label(
                    RichText::new("acme.com = anyone there (and subdomains) · bob@acme.com = one address · *@acme.com = wildcard")
                        .small()
                        .weak(),
                );
            }
        });
    ui.add_space(8.0);
    changed
}

/// What a value means, plus a warning for likely mistakes.
fn describe(kind: Kind, v: &str) -> (String, Option<String>) {
    let v = v.trim();
    match kind {
        Kind::Phrase => (
            "case-insensitive".into(),
            (v.chars().count() < 3).then(|| "Very short: likely matches a lot of mail.".into()),
        ),
        Kind::Mailbox => (
            if v.contains('/') {
                "path".into()
            } else {
                "name".into()
            },
            None,
        ),
        Kind::MimeType => (
            if v == "*" {
                "any file".into()
            } else if v.ends_with("/*") {
                "family".into()
            } else {
                "file type".into()
            },
            (!v.contains('/') && v != "*")
                .then(|| "Use a MIME type like image/png or image/*.".into()),
        ),
        Kind::Address => {
            let warn = if v.contains(char::is_whitespace) {
                Some("Contains a space, so it can't match an address.".into())
            } else {
                v.strip_prefix('@')
                    .map(|rest| format!("Matches nothing. Use {rest} or *{v}."))
            };
            let meaning = if v.starts_with('@') {
                "matches nothing".into()
            } else if v.contains('*') || v.contains('?') {
                "pattern".into()
            } else if !v.contains('@') {
                "domain + subdomains".into()
            } else {
                "exact address".into()
            };
            (meaning, warn)
        }
    }
}

/// The rule in one plain-English sentence.
fn summarize(rule: &Rule, allow: bool) -> String {
    let quote = |v: &Vec<String>| {
        v.iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("“{s}”"))
            .collect::<Vec<_>>()
    };
    let addr = |v: &Vec<String>| {
        v.iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.contains('*') || s.contains('?') || s.contains('@') {
                    s.to_string()
                } else {
                    format!("anyone at {s}")
                }
            })
            .collect::<Vec<_>>()
    };
    let or = |items: Vec<String>| match items.len() {
        0 => None,
        1 => Some(items[0].clone()),
        n => Some(format!("{} or {}", items[..n - 1].join(", "), items[n - 1])),
    };
    let parts: Vec<String> = [
        or(addr(&rule.from)).map(|s| format!("from {s}")),
        or(addr(&rule.to)).map(|s| format!("sent to {s}")),
        or(quote(&rule.subject_contains)).map(|s| format!("with {s} in the subject")),
        or(quote(&rule.body_contains)).map(|s| format!("containing {s} in the text")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        return "This rule has no conditions yet, so it matches nothing. Add a value below.".into();
    }
    let what = match parts.len() {
        1 => parts[0].clone(),
        n => format!("{}, and {}", parts[..n - 1].join(", "), parts[n - 1]),
    };
    let sentence = if allow {
        format!("Claude can see emails {what}.")
    } else {
        format!("Claude can't see emails {what}, even when an allow rule matches.")
    };
    if rule.enabled {
        sentence
    } else {
        format!("Disabled. When enabled: {sentence}")
    }
}
