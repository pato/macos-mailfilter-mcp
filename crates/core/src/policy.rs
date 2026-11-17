//! The policy file: which messages the assistant may see.
//!
//! Semantics (fail-closed):
//! * A message is visible only if at least one enabled `allow` rule matches
//!   and no enabled `deny` rule matches.
//! * Within a rule, every non-empty field must match (AND).
//! * Within a field, any one entry may match (OR).
//! * A rule with no conditions at all matches nothing.
//! * Messages in `settings.excluded_mailboxes`, or older than
//!   `settings.since`, are never visible.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Policy {
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub allow: Vec<Rule>,
    #[serde(default)]
    pub deny: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Mailbox names (last path component or full path, case-insensitive)
    /// that are never visible.
    pub excluded_mailboxes: Vec<String>,
    /// Only messages received on or after this date (YYYY-MM-DD).
    pub since: String,
    /// Truncate message bodies to this many characters.
    pub max_body_chars: usize,
    /// Remove quoted replies ("> ..." lines and "On ... wrote:" tails), which
    /// often contain mail from people outside the filter.
    pub strip_quoted: bool,
    /// List attachments (name, type, size) of visible messages.
    pub show_attachment_names: bool,
    /// Let the assistant open attachment contents of visible messages.
    pub attachment_content: bool,
    /// MIME types whose contents may be opened, e.g. `image/*`, `application/pdf`.
    pub attachment_types: Vec<String>,
    /// Largest attachment that may be opened, in megabytes.
    pub max_attachment_mb: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            excluded_mailboxes: ["Spam", "Junk", "Trash", "Deleted Messages", "Drafts"]
                .map(String::from)
                .to_vec(),
            since: String::new(),
            max_body_chars: 20_000,
            strip_quoted: true,
            show_attachment_names: true,
            attachment_content: false,
            attachment_types: ["image/*", "application/pdf"].map(String::from).to_vec(),
            max_attachment_mb: 25,
        }
    }
}

impl Settings {
    /// Whether attachment contents of this MIME type may be opened.
    pub fn attachment_type_allowed(&self, mime: &str) -> bool {
        let mime = mime.to_ascii_lowercase();
        active(&self.attachment_types).any(|t| {
            let t = t.to_ascii_lowercase();
            match t.strip_suffix("/*") {
                Some(prefix) => mime.split('/').next() == Some(prefix),
                None => t == "*" || t == mime,
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    /// Sender address patterns. `*` and `?` are wildcards; a pattern without
    /// `@` is a domain and also matches its subdomains.
    pub from: Vec<String>,
    /// Recipient (To/Cc/Bcc) address patterns, same syntax as `from`.
    pub to: Vec<String>,
    /// Case-insensitive substrings of the subject.
    pub subject_contains: Vec<String>,
    /// Case-insensitive substrings of the message text.
    pub body_contains: Vec<String>,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            name: "New rule".into(),
            enabled: true,
            from: vec![],
            to: vec![],
            subject_contains: vec![],
            body_contains: vec![],
        }
    }
}

/// Non-empty, trimmed entries of a field.
pub(crate) fn active(values: &[String]) -> impl Iterator<Item = &str> {
    values.iter().map(|v| v.trim()).filter(|v| !v.is_empty())
}

impl Rule {
    pub fn has_conditions(&self) -> bool {
        [
            &self.from,
            &self.to,
            &self.subject_contains,
            &self.body_contains,
        ]
        .iter()
        .any(|f| active(f).next().is_some())
    }

    pub fn needs_body(&self) -> bool {
        active(&self.body_contains).next().is_some()
    }

    /// Trim entries and drop empty ones.
    pub fn normalize(&mut self) {
        for f in [
            &mut self.from,
            &mut self.to,
            &mut self.subject_contains,
            &mut self.body_contains,
        ] {
            *f = active(f).map(String::from).collect();
        }
        self.name = self.name.trim().to_string();
    }
}

impl Policy {
    pub fn default_path() -> PathBuf {
        if let Some(p) = std::env::var_os("MAILFILTER_POLICY") {
            return PathBuf::from(p);
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("mailfilter")
            .join("policy.toml")
    }

    /// Load a policy. A missing file is an empty (deny-everything) policy.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Normalize and write atomically.
    pub fn save(&mut self, path: &Path) -> Result<()> {
        self.normalize();
        self.validate()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn normalize(&mut self) {
        self.allow
            .iter_mut()
            .chain(&mut self.deny)
            .for_each(Rule::normalize);
        self.settings.excluded_mailboxes = active(&self.settings.excluded_mailboxes)
            .map(String::from)
            .collect();
        self.settings.since = self.settings.since.trim().to_string();
        self.settings.attachment_types = active(&self.settings.attachment_types)
            .map(String::from)
            .collect();
    }

    pub fn validate(&self) -> Result<()> {
        self.since_timestamp()?;
        Ok(())
    }

    /// `settings.since` as a unix timestamp (0 when unset).
    pub fn since_timestamp(&self) -> Result<i64> {
        let s = self.settings.since.trim();
        if s.is_empty() {
            return Ok(0);
        }
        let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .with_context(|| format!("`since` must be YYYY-MM-DD, got {s:?}"))?;
        Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp())
    }

    /// Problems worth showing to the person editing the policy.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = vec![];
        if !self.allow.iter().any(|r| r.enabled && r.has_conditions()) {
            w.push("No enabled allow rule has conditions: nothing is visible.".into());
        }
        for (kind, rules) in [("Allow", &self.allow), ("Deny", &self.deny)] {
            for r in rules.iter().filter(|r| r.enabled && !r.has_conditions()) {
                w.push(format!(
                    "{kind} rule \"{}\" has no conditions and matches nothing.",
                    r.name
                ));
            }
        }
        if let Err(e) = self.since_timestamp() {
            w.push(e.to_string());
        }
        w
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_policy_is_valid() {
        let p: Policy = toml::from_str(include_str!("../../../policy.example.toml")).unwrap();
        assert_eq!(p.allow.len(), 2);
        assert!(p.warnings().is_empty(), "{:?}", p.warnings());
    }

    #[test]
    fn attachment_types() {
        let s = Settings::default();
        assert!(s.attachment_type_allowed("image/jpeg"));
        assert!(s.attachment_type_allowed("APPLICATION/PDF"));
        assert!(!s.attachment_type_allowed("application/zip"));
        assert!(!s.attachment_type_allowed("imagex/png"));
        let none = Settings {
            attachment_types: vec!["".into()],
            ..Settings::default()
        };
        assert!(!none.attachment_type_allowed("image/png"));
    }

    #[test]
    fn save_normalizes_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/policy.toml");
        let mut p = Policy::default();
        p.allow.push(Rule {
            from: vec![" a.com ".into(), "".into()],
            ..Default::default()
        });
        p.save(&path).unwrap();
        let loaded = Policy::load(&path).unwrap();
        assert_eq!(loaded.allow[0].from, vec!["a.com".to_string()]);
        assert_eq!(loaded, p);
    }
}
