//! The policy-enforcing gateway. This is the only way the MCP server reaches
//! mail: every message it returns has passed [`Matcher::evaluate`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::matcher::{LazyBody, Matcher, address_matches, contains_ci};
use crate::policy::{Policy, Settings};
use crate::store::{Envelope, Store};

/// Upper bound on message files parsed during one search (text-index hits
/// are cheap and don't count).
const BODY_READ_BUDGET: usize = 1500;
const MAX_LIMIT: usize = 100;
const MAX_THREAD: usize = 25;

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct SearchQuery {
    /// Free text matched against subject, sender, preview and body.
    pub text: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    /// YYYY-MM-DD, inclusive.
    pub since: Option<String>,
    /// YYYY-MM-DD, exclusive.
    pub until: Option<String>,
    pub unread_only: bool,
    pub limit: Option<usize>,
    /// Opaque cursor from a previous result's `next_cursor`.
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub id: i64,
    pub thread_id: i64,
    pub date: String,
    pub from: String,
    pub from_name: String,
    pub to: Vec<String>,
    pub subject: String,
    pub mailbox: String,
    pub preview: String,
    pub unread: bool,
    pub flagged: bool,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub messages: Vec<Summary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Address {
    pub name: String,
    pub address: String,
}

#[derive(Debug, Serialize)]
pub struct MessageView {
    #[serde(flatten)]
    pub summary: Summary,
    pub to_full: Vec<Address>,
    pub cc: Vec<Address>,
    pub body: String,
    pub body_truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentInfo>,
}

#[derive(Debug, Serialize)]
pub struct AttachmentInfo {
    /// Pass to `get_attachment`.
    pub index: usize,
    pub name: String,
    pub mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// False when Apple Mail has not downloaded it.
    pub available: bool,
}

/// Contents of one attachment, released by [`Gateway::get_attachment`].
#[derive(Debug)]
pub struct AttachmentData {
    pub index: usize,
    pub name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

pub struct Gateway {
    store: Store,
    policy_path: PathBuf,
    policy: Policy,
    policy_error: Option<String>,
    policy_stamp: Option<SystemTime>,
    /// Cached verdicts that required reading the body, keyed by message id.
    verdicts: HashMap<i64, bool>,
    envelopes: Arc<Vec<Envelope>>,
}

impl Gateway {
    pub fn open(policy_path: PathBuf) -> Result<Self> {
        Self::with_store(Store::open_default()?, policy_path)
    }

    pub(crate) fn with_store(store: Store, policy_path: PathBuf) -> Result<Self> {
        let mut g = Self {
            envelopes: Arc::new(store.envelopes().to_vec()),
            store,
            policy_path,
            policy: Policy::default(),
            policy_error: None,
            policy_stamp: None,
            verdicts: HashMap::new(),
        };
        g.reload_policy();
        Ok(g)
    }

    pub fn policy_path(&self) -> &PathBuf {
        &self.policy_path
    }

    /// Reload the policy if the file changed. An unreadable or invalid policy
    /// becomes the empty policy (nothing visible).
    fn reload_policy(&mut self) {
        let stamp = std::fs::metadata(&self.policy_path)
            .and_then(|m| m.modified())
            .ok();
        if stamp == self.policy_stamp && self.policy_stamp.is_some() {
            return;
        }
        self.policy_stamp = stamp;
        self.verdicts.clear();
        match Policy::load(&self.policy_path).and_then(|p| p.validate().map(|_| p)) {
            Ok(p) => {
                self.policy = p;
                self.policy_error = None;
            }
            Err(e) => {
                eprintln!("mailfilter: invalid policy, denying all: {e:#}");
                self.policy = Policy::default();
                self.policy_error = Some(
                    "The mail filter policy is invalid, so no mail is visible. \
                     Ask the user to fix it in the mailfilter editor."
                        .into(),
                );
            }
        }
    }

    fn refresh(&mut self) -> Result<()> {
        self.reload_policy();
        let before = self.store.envelopes().as_ptr();
        self.store.refresh()?;
        if self.store.envelopes().as_ptr() != before
            || self.envelopes.len() != self.store.envelopes().len()
        {
            self.envelopes = Arc::new(self.store.envelopes().to_vec());
            self.verdicts.clear();
        }
        Ok(())
    }

    pub fn search(&mut self, q: &SearchQuery) -> Result<SearchResult> {
        self.refresh()?;
        let limit = q.limit.unwrap_or(20).clamp(1, MAX_LIMIT);
        let since = q.since.as_deref().map(parse_date).transpose()?;
        let until = q.until.as_deref().map(parse_date).transpose()?;
        let cursor = q.cursor.as_deref().map(parse_cursor).transpose()?;
        let text = q
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase);

        let envelopes = Arc::clone(&self.envelopes);
        let reads_at_start = self.store.file_reads();
        let mut out = Vec::new();
        let mut next_cursor = None;
        let mut note = self.policy_error.clone();

        for env in envelopes.iter() {
            let key = (env.date_received, env.id);
            if cursor.is_some_and(|c| key >= c) {
                continue;
            }
            if self.store.file_reads() - reads_at_start >= BODY_READ_BUDGET {
                next_cursor = Some(format_cursor(key));
                note.get_or_insert_with(|| {
                    "Stopped early to bound work; call again with next_cursor for older mail."
                        .into()
                });
                break;
            }
            // Cheap query filters first (they only narrow, never widen).
            if since.is_some_and(|s| env.date_received < s)
                || until.is_some_and(|u| env.date_received >= u)
                || (q.unread_only && env.read)
                || q.from
                    .as_deref()
                    .is_some_and(|f| !party_matches(f, &env.from_address, &env.from_name))
                || q.to
                    .as_deref()
                    .is_some_and(|t| !env.recipients.iter().any(|r| party_matches(t, r, "")))
                || q.subject
                    .as_deref()
                    .is_some_and(|s| !contains_ci(&env.subject, s))
            {
                continue;
            }
            let Self {
                store,
                policy,
                verdicts,
                ..
            } = self;
            let mut body = LazyBody::new(|n| store.text_contains(&env.copy_ids, n));
            if !check(policy, verdicts, env, &mut body) {
                continue;
            }
            if let Some(t) = &text {
                let header_hit = env.subject.to_lowercase().contains(t)
                    || env.from_address.to_lowercase().contains(t)
                    || env.from_name.to_lowercase().contains(t)
                    || env.snippet.to_lowercase().contains(t);
                if !header_hit && body.contains_any(std::slice::from_ref(t)) != Some(true) {
                    continue;
                }
            }
            out.push(summary(env));
            if out.len() == limit {
                next_cursor = Some(format_cursor(key));
                break;
            }
        }
        self.store.flush_index();
        Ok(SearchResult {
            messages: out,
            next_cursor,
            note,
        })
    }

    fn find(&self, id: i64) -> Option<Envelope> {
        self.envelopes
            .iter()
            .find(|e| e.copy_ids.contains(&id))
            .cloned()
    }

    fn not_found() -> anyhow::Error {
        anyhow!("message not found")
    }

    /// Envelope by id, only if visible. Hidden and nonexistent look the same.
    fn visible_envelope(&mut self, id: i64) -> Result<Envelope> {
        self.refresh()?;
        let env = self.find(id).ok_or_else(Self::not_found)?;
        let Self {
            store,
            policy,
            verdicts,
            ..
        } = self;
        let mut body = LazyBody::new(|n| store.text_contains(&env.copy_ids, n));
        let visible = check(policy, verdicts, &env, &mut body);
        drop(body);
        if visible {
            Ok(env)
        } else {
            Err(Self::not_found())
        }
    }

    pub fn get_message(&mut self, id: i64) -> Result<MessageView> {
        let env = self.visible_envelope(id)?;
        self.view(&env)
    }

    fn view(&mut self, env: &Envelope) -> Result<MessageView> {
        Ok(render_view(&mut self.store, &self.policy.settings, env))
    }

    /// Contents of attachment `index` of a visible message, if the policy
    /// allows opening attachments of that type and size.
    pub fn get_attachment(&mut self, id: i64, index: usize) -> Result<AttachmentData> {
        let env = self.visible_envelope(id)?;
        let settings = self.policy.settings.clone();
        if !settings.attachment_content {
            return Err(anyhow!(
                "Opening attachments is turned off in the user's mail filter policy."
            ));
        }
        let max = u64::from(settings.max_attachment_mb) * 1024 * 1024;
        let (a, bytes) = self.store.attachment_bytes(&env.copy_ids, index)?;
        if !settings.attachment_type_allowed(&a.mime) {
            return Err(anyhow!(
                "The mail filter policy does not allow opening {} attachments.",
                a.mime
            ));
        }
        if bytes.len() as u64 > max {
            return Err(anyhow!(
                "Attachment is {:.1} MB; the policy limit is {} MB.",
                bytes.len() as f64 / 1048576.0,
                settings.max_attachment_mb
            ));
        }
        Ok(AttachmentData {
            index,
            name: a.name,
            mime_type: a.mime,
            bytes,
        })
    }

    /// Visible messages of the thread containing `id`, oldest first.
    pub fn get_thread(&mut self, id: i64) -> Result<Vec<MessageView>> {
        let root = self.visible_envelope(id)?;
        if root.conversation_id == 0 {
            return Ok(vec![self.view(&root)?]);
        }
        let members: Vec<Envelope> = self
            .envelopes
            .iter()
            .filter(|e| e.conversation_id == root.conversation_id)
            .cloned()
            .collect();
        let mut visible = Vec::new();
        for env in members.iter().rev() {
            let Self {
                store,
                policy,
                verdicts,
                ..
            } = self;
            let mut body = LazyBody::new(|n| store.text_contains(&env.copy_ids, n));
            if check(policy, verdicts, env, &mut body) {
                visible.push(env.clone());
            }
            if visible.len() == MAX_THREAD {
                break;
            }
        }
        visible.iter().map(|e| self.view(e)).collect()
    }
}

/// A message as the assistant receives it, under `settings` (quote
/// stripping, truncation, attachment listing). Does not check visibility.
pub(crate) fn render_view(store: &mut Store, settings: &Settings, env: &Envelope) -> MessageView {
    let s = settings;
    let (max, strip, show_att) = (s.max_body_chars, s.strip_quoted, s.show_attachment_names);
    let content = store.content(&env.copy_ids).unwrap_or_default();
    let mut body = content.text;
    if strip {
        body = strip_quoted(&body);
    }
    let truncated = body.chars().count() > max;
    if truncated {
        body = body.chars().take(max).collect();
    }
    let addrs = |v: Vec<(String, String)>| {
        v.into_iter()
            .map(|(name, address)| Address { name, address })
            .collect()
    };
    MessageView {
        summary: summary(env),
        to_full: addrs(content.to),
        cc: addrs(content.cc),
        body,
        body_truncated: truncated,
        attachments: if show_att {
            content
                .attachments
                .into_iter()
                .enumerate()
                .map(|(index, a)| AttachmentInfo {
                    index,
                    available: a.available(),
                    name: a.name,
                    mime_type: a.mime,
                    size_bytes: a.size,
                })
                .collect()
        } else {
            vec![]
        },
    }
}

/// Policy check with a cache for verdicts that needed the body.
fn check(
    policy: &Policy,
    verdicts: &mut HashMap<i64, bool>,
    env: &Envelope,
    body: &mut LazyBody,
) -> bool {
    if let Some(&v) = verdicts.get(&env.id) {
        return v;
    }
    let v = Matcher::new(policy).evaluate(env, body).is_visible();
    if body.was_loaded() {
        verdicts.insert(env.id, v);
    }
    v
}

/// A query `from`/`to`: an address pattern if it looks like one, else a
/// substring of the address or display name.
fn party_matches(q: &str, address: &str, name: &str) -> bool {
    let q = q.trim();
    if q.contains('*') || q.contains('?') {
        return address_matches(q, address);
    }
    contains_ci(address, q) || contains_ci(name, q)
}

fn summary(env: &Envelope) -> Summary {
    Summary {
        id: env.id,
        thread_id: env.conversation_id,
        date: format_date(env.date_received),
        from: env.from_address.clone(),
        from_name: env.from_name.clone(),
        to: env.recipients.clone(),
        subject: env.subject.clone(),
        mailbox: display_mailbox(&env.mailboxes),
        preview: env.snippet.chars().take(300).collect(),
        unread: !env.read,
        flagged: env.flagged,
    }
}

/// Prefer a specific mailbox over Gmail's catch-all.
pub(crate) fn display_mailbox(mailboxes: &[String]) -> String {
    mailboxes
        .iter()
        .find(|m| !m.ends_with("All Mail"))
        .or(mailboxes.first())
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn format_date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M %z")
                .to_string()
        })
        .unwrap_or_default()
}

fn parse_date(s: &str) -> Result<i64> {
    let d = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .map_err(|_| anyhow!("dates must be YYYY-MM-DD, got {s:?}"))?;
    Ok(d.and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .earliest()
        .map_or(0, |d| d.timestamp()))
}

fn format_cursor((date, id): (i64, i64)) -> String {
    format!("{date}.{id}")
}

fn parse_cursor(s: &str) -> Result<(i64, i64)> {
    let (d, i) = s.split_once('.').ok_or_else(|| anyhow!("invalid cursor"))?;
    Ok((d.parse()?, i.parse()?))
}

/// Remove quoted reply text: `>` lines and everything after a reply header
/// ("On … wrote:", "Am … schrieb …:", "-----Original Message-----", Outlook's
/// underscore separator).
pub fn strip_quoted(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        let next = lines.get(i + 1).map(|l| l.trim()).unwrap_or("");
        let reply_header = |l: &str| {
            (l.starts_with("On ") && (l.ends_with("wrote:") || next.ends_with("wrote:")))
                || (l.starts_with("Am ")
                    && (l.ends_with(':') && l.contains("schrieb")
                        || next.ends_with(':') && next.contains("schrieb")))
        };
        if reply_header(t)
            || t.starts_with("-----Original Message-----")
            || t.starts_with("-----Ursprüngliche Nachricht-----")
            || (t.starts_with("________________") && next.starts_with("From:"))
        {
            out.push("[quoted text removed]");
            break;
        }
        if t.starts_with('>') {
            continue;
        }
        out.push(line);
    }
    out.join("\n").trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_replies() {
        let t = "Thanks!\n\nOn Mon, Jan 1, 2024 at 10:00 Bob <b@x.com>\nwrote:\n> secret\n> more";
        assert_eq!(strip_quoted(t), "Thanks!\n\n[quoted text removed]");
        let t = "Hi\n> quoted line\nmine";
        assert_eq!(strip_quoted(t), "Hi\nmine");
        let t = "Ok\n-----Original Message-----\nFrom: x";
        assert_eq!(strip_quoted(t), "Ok\n[quoted text removed]");
        let t = "Danke\nAm 01.01.2024 um 10:00 schrieb Bob <b@x.com>:\nalt";
        assert_eq!(strip_quoted(t), "Danke\n[quoted text removed]");
    }

    #[test]
    fn cursor_roundtrip() {
        assert_eq!(parse_cursor(&format_cursor((17, 4))).unwrap(), (17, 4));
        assert!(parse_cursor("nope").is_err());
    }
}

/// End-to-end enforcement tests against a synthetic Mail store.
#[cfg(test)]
mod store_tests {
    use super::*;
    use crate::store::Store;
    use rusqlite::Connection;
    use std::path::Path;

    struct Msg {
        id: i64,
        global: i64,
        conv: i64,
        mailbox: i64,
        from: &'static str,
        to: &'static str,
        subject: &'static str,
        body: &'static str,
        date: i64,
    }

    fn build_store(dir: &Path, msgs: &[Msg]) {
        let data = dir.join("MailData");
        std::fs::create_dir_all(&data).unwrap();
        let db = Connection::open(data.join("Envelope Index")).unwrap();
        db.execute_batch(
            "CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
             CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT, comment TEXT);
             CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
             CREATE TABLE summaries (ROWID INTEGER PRIMARY KEY, summary TEXT);
             CREATE TABLE recipients (ROWID INTEGER PRIMARY KEY, message INTEGER, address INTEGER, type INTEGER);
             CREATE TABLE messages (ROWID INTEGER PRIMARY KEY, global_message_id INTEGER, conversation_id INTEGER,
               mailbox INTEGER, sender INTEGER, subject_prefix TEXT, subject INTEGER, summary INTEGER,
               date_received INTEGER, read INTEGER, flagged INTEGER, deleted INTEGER);
             INSERT INTO mailboxes VALUES (1, 'imap://ACC/INBOX'), (2, 'imap://ACC/%5BGmail%5D/Spam'),
               (3, 'imap://ACC/%5BGmail%5D/All%20Mail');",
        )
        .unwrap();
        for m in msgs {
            db.execute(
                "INSERT INTO addresses VALUES (?1, ?2, '')",
                (m.id * 10, m.from),
            )
            .unwrap();
            db.execute(
                "INSERT INTO addresses VALUES (?1, ?2, '')",
                (m.id * 10 + 1, m.to),
            )
            .unwrap();
            db.execute("INSERT INTO subjects VALUES (?1, ?2)", (m.id, m.subject))
                .unwrap();
            db.execute(
                "INSERT INTO recipients (message, address, type) VALUES (?1, ?2, 0)",
                (m.id, m.id * 10 + 1),
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, NULL, ?7, 0, 0, 0)",
                (m.id, m.global, m.conv, m.mailbox, m.id * 10, m.id, m.date),
            )
            .unwrap();
            let raw = format!(
                "From: {}\r\nTo: {}\r\nSubject: {}\r\n\r\n{}\r\n",
                m.from, m.to, m.subject, m.body
            );
            let msgdir = dir.join("ACC/INBOX.mbox/X/Data/Messages");
            std::fs::create_dir_all(&msgdir).unwrap();
            std::fs::write(
                msgdir.join(format!("{}.emlx", m.id)),
                format!("{}\n{}<plist/>", raw.len(), raw),
            )
            .unwrap();
        }
    }

    fn gateway(policy: &str) -> (tempfile::TempDir, Gateway) {
        let dir = tempfile::tempdir().unwrap();
        let m = |id, global, conv, mailbox, from, subject, body, date| Msg {
            id,
            global,
            conv,
            mailbox,
            from,
            to: "me@me.com",
            subject,
            body,
            date,
        };
        build_store(
            dir.path(),
            &[
                m(
                    1,
                    1,
                    7,
                    1,
                    "alice@acme.com",
                    "Invoice 1",
                    "pay now. project-x",
                    1000,
                ),
                m(2, 2, 7, 1, "hr@acme.com", "Salary", "confidential", 2000),
                m(
                    3,
                    3,
                    7,
                    1,
                    "bob@other.com",
                    "Re: Invoice 1",
                    "On Mon Bob wrote:\n> secret",
                    3000,
                ),
                m(4, 4, 0, 2, "alice@acme.com", "Spammy", "x", 4000),
                // Same message (global 5) in INBOX and Spam: hidden.
                m(5, 5, 0, 1, "alice@acme.com", "Dup", "x", 5000),
                m(6, 5, 0, 2, "alice@acme.com", "Dup", "x", 5000),
                m(
                    8,
                    8,
                    0,
                    1,
                    "carol@other.com",
                    "Notes",
                    "about project-x",
                    6000,
                ),
            ],
        );
        let policy_path = dir.path().join("policy.toml");
        std::fs::write(&policy_path, policy).unwrap();
        let store = Store::open(dir.path().to_path_buf())
            .unwrap()
            .with_index(&dir.path().join("index.sqlite"));
        let g = Gateway::with_store(store, policy_path).unwrap();
        (dir, g)
    }

    fn ids(r: &SearchResult) -> Vec<i64> {
        r.messages.iter().map(|m| m.id).collect()
    }

    const POLICY: &str = r#"
        [[allow]]
        name = "acme"
        from = ["acme.com"]
        [[allow]]
        name = "project-x"
        body_contains = ["PROJECT-X"]
        [[deny]]
        from = ["hr@acme.com"]
    "#;

    #[test]
    fn search_only_returns_allowed() {
        let (_d, mut g) = gateway(POLICY);
        let r = g.search(&SearchQuery::default()).unwrap();
        // 8: body rule; 1: domain; 2 denied; 3 other sender; 4 spam; 5/6 dup with a spam copy.
        assert_eq!(ids(&r), vec![8, 1]);
    }

    #[test]
    fn query_cannot_widen() {
        let (_d, mut g) = gateway(POLICY);
        for q in [
            SearchQuery {
                from: Some("hr@acme.com".into()),
                ..Default::default()
            },
            SearchQuery {
                text: Some("confidential".into()),
                ..Default::default()
            },
            SearchQuery {
                from: Some("*".into()),
                ..Default::default()
            },
            SearchQuery {
                subject: Some("Spammy".into()),
                ..Default::default()
            },
        ] {
            let r = g.search(&q).unwrap();
            assert!(
                ids(&r).iter().all(|i| [1, 8].contains(i)),
                "{q:?} -> {:?}",
                ids(&r)
            );
        }
        let r = g
            .search(&SearchQuery {
                text: Some("pay now".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ids(&r), vec![1]);
    }

    #[test]
    fn hidden_messages_are_not_found() {
        let (_d, mut g) = gateway(POLICY);
        for id in [2, 3, 4, 5, 6, 999] {
            assert_eq!(
                g.get_message(id).unwrap_err().to_string(),
                "message not found",
                "id {id}"
            );
            assert!(g.get_thread(id).is_err(), "thread {id}");
        }
        assert!(g.get_message(1).unwrap().body.contains("pay now"));
    }

    #[test]
    fn thread_excludes_hidden_members() {
        let (_d, mut g) = gateway(POLICY);
        let t = g.get_thread(1).unwrap();
        assert_eq!(t.iter().map(|m| m.summary.id).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn invalid_or_missing_policy_hides_everything() {
        let (_d, mut g) = gateway("not [valid toml");
        let r = g.search(&SearchQuery::default()).unwrap();
        assert!(r.messages.is_empty() && r.note.is_some());
        assert!(g.get_message(1).is_err());
        let (d, mut g) = gateway(POLICY);
        std::fs::remove_file(d.path().join("policy.toml")).unwrap();
        g.policy_stamp = Some(std::time::SystemTime::UNIX_EPOCH); // force reload check
        assert!(
            g.search(&SearchQuery::default())
                .unwrap()
                .messages
                .is_empty()
        );
    }

    #[test]
    fn pagination() {
        let (_d, mut g) = gateway(POLICY);
        let r = g
            .search(&SearchQuery {
                limit: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ids(&r), vec![8]);
        let r = g
            .search(&SearchQuery {
                limit: Some(1),
                cursor: r.next_cursor,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ids(&r), vec![1]);
    }

    /// Message 1 (visible) and 2 (hidden) get attachments: an inline PDF, a
    /// placeholder PNG whose file Mail stored separately, and an inline zip.
    fn add_attachments(dir: &Path, id: i64, from: &str) {
        let data = dir.join("ACC/INBOX.mbox/X/Data");
        let raw = format!(
            concat!(
                "From: {from}\r\nTo: me@me.com\r\nSubject: Files\r\n",
                "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
                "--b\r\nContent-Type: text/plain\r\n\r\npay now. project-x\r\n",
                "--b\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n",
                "Content-Disposition: attachment; filename=\"a.pdf\"\r\n",
                "Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQgdGVzdA==\r\n",
                "--b\r\nContent-Type: image/png; name=\"b.png\"\r\n",
                "Content-Disposition: attachment; filename=\"b.png\"\r\n",
                "Content-Transfer-Encoding: base64\r\nX-Apple-Content-Length: 7\r\n\r\n\r\n",
                "--b\r\nContent-Type: application/zip; name=\"c.zip\"\r\n",
                "Content-Disposition: attachment; filename=\"c.zip\"\r\n",
                "Content-Transfer-Encoding: base64\r\n\r\nUEsDBA==\r\n",
                "--b--\r\n"
            ),
            from = from
        );
        std::fs::write(
            data.join(format!("Messages/{id}.partial.emlx")),
            format!("{}\n{}<plist/>", raw.len(), raw),
        )
        .unwrap();
        std::fs::remove_file(data.join(format!("Messages/{id}.emlx"))).unwrap();
        let att = data.join(format!("Attachments/{id}/3"));
        std::fs::create_dir_all(&att).unwrap();
        std::fs::write(att.join("b.png"), b"PNGDATA").unwrap();
    }

    fn attachment_gateway(settings: &str) -> (tempfile::TempDir, Gateway) {
        let (d, g) = gateway(&format!("{POLICY}\n[settings]\n{settings}\n"));
        add_attachments(d.path(), 1, "alice@acme.com");
        add_attachments(d.path(), 2, "hr@acme.com");
        (d, g)
    }

    #[test]
    fn attachments_listed_with_stored_files() {
        let (_d, mut g) = attachment_gateway("");
        let v = g.get_message(1).unwrap();
        let list: Vec<_> = v
            .attachments
            .iter()
            .map(|a| {
                (
                    a.index,
                    a.name.as_str(),
                    a.mime_type.as_str(),
                    a.size_bytes,
                    a.available,
                )
            })
            .collect();
        assert_eq!(
            list,
            vec![
                (0, "a.pdf", "application/pdf", Some(13), true),
                (1, "b.png", "image/png", Some(7), true),
                (2, "c.zip", "application/zip", Some(4), true),
            ]
        );
    }

    #[test]
    fn attachment_content_off_by_default() {
        let (_d, mut g) = attachment_gateway("");
        let e = g.get_attachment(1, 0).unwrap_err().to_string();
        assert!(e.contains("turned off"), "{e}");
    }

    #[test]
    fn attachment_content_enforced() {
        let (_d, mut g) = attachment_gateway("attachment_content = true");
        let pdf = g.get_attachment(1, 0).unwrap();
        assert_eq!(
            (pdf.name.as_str(), pdf.bytes.as_slice()),
            ("a.pdf", &b"%PDF-1.4 test"[..])
        );
        let png = g.get_attachment(1, 1).unwrap();
        assert_eq!(png.bytes, b"PNGDATA");
        // Type not in attachment_types.
        assert!(
            g.get_attachment(1, 2)
                .unwrap_err()
                .to_string()
                .contains("application/zip")
        );
        assert!(g.get_attachment(1, 9).is_err());
        // Hidden message: indistinguishable from a missing one.
        for i in 0..3 {
            assert_eq!(
                g.get_attachment(2, i).unwrap_err().to_string(),
                "message not found"
            );
        }
        assert_eq!(
            g.get_attachment(999, 0).unwrap_err().to_string(),
            "message not found"
        );
    }

    #[test]
    fn attachment_size_limit() {
        let (_d, mut g) = attachment_gateway("attachment_content = true\nmax_attachment_mb = 0");
        assert!(
            g.get_attachment(1, 0)
                .unwrap_err()
                .to_string()
                .contains("limit")
        );
    }

    #[test]
    fn text_index_serves_repeat_searches_identically() {
        let (_d, mut g) = gateway(POLICY);
        let first = ids(&g.search(&SearchQuery::default()).unwrap());
        let parsed = g.store.file_reads();
        assert!(parsed > 0);
        // A fresh gateway on the same index: no verdict cache, files untouched.
        g.verdicts.clear();
        let again = ids(&g.search(&SearchQuery::default()).unwrap());
        assert_eq!(again, first);
        assert_eq!(
            g.store.file_reads(),
            parsed,
            "second run served from the index"
        );
        let q = SearchQuery {
            text: Some("pay now".into()),
            ..Default::default()
        };
        assert_eq!(ids(&g.search(&q).unwrap()), vec![1]);
        let after_text = g.store.file_reads();
        assert_eq!(ids(&g.search(&q).unwrap()), vec![1]);
        assert_eq!(
            g.store.file_reads(),
            after_text,
            "repeat text search served from the index"
        );
    }

    #[test]
    fn changed_file_is_reindexed() {
        let (d, mut g) = gateway(POLICY);
        assert_eq!(ids(&g.search(&SearchQuery::default()).unwrap()), vec![8, 1]);
        // Message 8 is visible only through its text ("project-x"). Rewrite it.
        let path = d.path().join("ACC/INBOX.mbox/X/Data/Messages/8.emlx");
        let raw =
            "From: carol@other.com\r\nTo: me@me.com\r\nSubject: Notes\r\n\r\nnothing relevant\r\n";
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, format!("{}\n{}<plist/>", raw.len(), raw)).unwrap();
        g.verdicts.clear();
        assert_eq!(ids(&g.search(&SearchQuery::default()).unwrap()), vec![1]);
    }
}
