//! Read-only access to Apple Mail's local store (`~/Library/Mail/V*`).
//!
//! This module is crate-private on purpose: everything outside the crate goes
//! through [`crate::Gateway`] (policy-enforced) or [`crate::Preview`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OpenFlags};

use crate::index::{self, TextIndex, default_index_path};

/// Header-level metadata of one message, from the Envelope Index.
#[derive(Debug, Clone)]
pub struct Envelope {
    pub id: i64,
    pub global_id: i64,
    /// Row ids of every copy (the `.emlx` file may exist under any of them).
    pub copy_ids: Vec<i64>,
    pub conversation_id: i64,
    /// Decoded mailbox paths of every copy, e.g. `INBOX`, `[Gmail]/All Mail`.
    /// (Gmail stores one copy per label.)
    pub mailboxes: Vec<String>,
    pub from_address: String,
    pub from_name: String,
    /// To, Cc and Bcc addresses.
    pub recipients: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub date_received: i64,
    pub read: bool,
    pub flagged: bool,
    /// Mail's index lists attachments for this message.
    pub has_attachments: bool,
}

/// Parsed content of one `.emlx` file.
#[derive(Debug, Clone, Default)]
pub struct Content {
    pub to: Vec<(String, String)>,
    pub cc: Vec<(String, String)>,
    /// Text shown to the assistant (the plain-text version when there is one).
    pub text: String,
    /// What text rules match against: every plain-text part plus the visible
    /// text of every HTML part. Senders often put different content (e.g. a
    /// signature) only in the HTML version of a multipart/alternative mail.
    pub searchable: String,
    pub attachments: Vec<Attachment>,
    /// The `.emlx` file this was read from.
    pub(crate) path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    /// Lowercase MIME type, e.g. `application/pdf`.
    pub mime: String,
    pub size: Option<u64>,
    pub(crate) source: AttachmentSource,
}

#[derive(Debug, Clone)]
pub(crate) enum AttachmentSource {
    /// The n-th attachment part inside the `.emlx`.
    Inline(u32),
    /// Stored by Mail next to the messages:
    /// `Data/…/Attachments/<message id>/<MIME part>/<file name>`.
    File(PathBuf),
    /// Listed in the message but not downloaded by Mail.
    Missing,
}

impl Attachment {
    pub fn available(&self) -> bool {
        !matches!(self.source, AttachmentSource::Missing)
    }
}

pub struct Store {
    root: PathBuf,
    db_path: PathBuf,
    envelopes: Vec<Envelope>, // newest first
    loaded_stamp: Option<SystemTime>,
    last_check: Option<Instant>,
    files: HashMap<i64, PathBuf>,
    last_file_scan: Option<Instant>,
    index: Option<TextIndex>,
    file_reads: usize,
    /// phrase -> message id -> (stamp, contains?) ; `None` = text unavailable.
    probe_memo: HashMap<String, HashMap<i64, (i64, Option<bool>)>>,
    /// During a bulk pass: message id -> (copy id, path, stamp), so each file
    /// is stat'ed once per pass rather than once per check.
    pass_stamps: Option<HashMap<i64, Option<FileStamp>>>,
}

/// Each memoized phrase costs ~25 bytes per indexed message.
const MAX_MEMO_PHRASES: usize = 32;

/// (copy id, message file, stamp).
type FileStamp = (i64, PathBuf, i64);

const RECHECK: Duration = Duration::from_secs(5);
const RESCAN_FILES: Duration = Duration::from_secs(30);

pub fn default_mail_root() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("MAILFILTER_MAIL_DIR") {
        return Ok(PathBuf::from(p));
    }
    let base = dirs::home_dir()
        .ok_or_else(|| anyhow!("no home directory"))?
        .join("Library/Mail");
    let mut versions: Vec<(u32, PathBuf)> = std::fs::read_dir(&base)
        .with_context(|| {
            format!(
                "cannot read {} (does this process have Full Disk Access?)",
                base.display()
            )
        })?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let n = e
                .file_name()
                .to_string_lossy()
                .strip_prefix('V')?
                .parse()
                .ok()?;
            Some((n, e.path()))
        })
        .collect();
    versions.sort();
    versions
        .pop()
        .map(|(_, p)| p)
        .ok_or_else(|| anyhow!("no Mail store found in {}", base.display()))
}

impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        let db_path = root.join("MailData/Envelope Index");
        if !db_path.exists() {
            return Err(anyhow!(
                "{} not found (Full Disk Access?)",
                db_path.display()
            ));
        }
        let mut s = Self {
            root,
            db_path,
            envelopes: vec![],
            loaded_stamp: None,
            last_check: None,
            files: HashMap::new(),
            last_file_scan: None,
            index: None,
            file_reads: 0,
            probe_memo: HashMap::new(),
            pass_stamps: None,
        };
        s.refresh()?;
        Ok(s)
    }

    /// The default Mail store, with the default text index attached (a
    /// failure to open the index only disables caching).
    pub fn open_default() -> Result<Self> {
        let mut s = Self::open(default_mail_root()?)?;
        match TextIndex::open(&default_index_path()) {
            Ok(i) => s.index = Some(i),
            Err(e) => eprintln!("mailfilter: text index disabled: {e:#}"),
        }
        Ok(s)
    }

    #[cfg(test)]
    pub(crate) fn with_index(mut self, path: &Path) -> Self {
        self.index = Some(TextIndex::open(path).unwrap());
        self
    }

    /// Message files parsed so far (index hits don't count).
    pub fn file_reads(&self) -> usize {
        self.file_reads
    }

    /// Commit pending index writes.
    pub fn flush_index(&mut self) {
        if let Some(i) = &mut self.index {
            i.flush();
        }
    }

    fn stamp(&self) -> Option<SystemTime> {
        let m = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let wal = self.db_path.with_file_name("Envelope Index-wal");
        m(&self.db_path).max(m(&wal))
    }

    /// Reload envelopes if the database changed (checked at most every few seconds).
    pub fn refresh(&mut self) -> Result<()> {
        if self.last_check.is_some_and(|t| t.elapsed() < RECHECK) {
            return Ok(());
        }
        self.last_check = Some(Instant::now());
        let stamp = self.stamp();
        if self.loaded_stamp.is_some() && stamp == self.loaded_stamp {
            return Ok(());
        }
        self.envelopes = load_envelopes(&self.db_path)?;
        self.loaded_stamp = stamp;
        Ok(())
    }

    /// All envelopes, newest first, one per message (duplicates across Gmail
    /// labels are collapsed).
    pub fn envelopes(&self) -> &[Envelope] {
        &self.envelopes
    }

    /// The message file for `id` and its metadata (a single `stat`).
    fn emlx_file(&mut self, id: i64) -> Option<(PathBuf, std::fs::Metadata)> {
        if let Some(p) = self.files.get(&id)
            && let Ok(m) = std::fs::metadata(p)
        {
            return Some((p.clone(), m));
        }
        let path = self.emlx_path(id)?;
        let meta = std::fs::metadata(&path).ok()?;
        Some((path, meta))
    }

    fn emlx_path(&mut self, id: i64) -> Option<PathBuf> {
        if let Some(p) = self.files.get(&id).filter(|p| p.exists()) {
            return Some(p.clone());
        }
        if self
            .last_file_scan
            .is_some_and(|t| t.elapsed() < RESCAN_FILES)
        {
            return None;
        }
        self.last_file_scan = Some(Instant::now());
        self.files = scan_emlx(&self.root);
        self.files.get(&id).cloned()
    }

    /// Whether the message text (lowercased, plain + HTML) contains any of
    /// `needles` (lowercased); `None` if the text is unavailable.
    ///
    /// Answers come from, in order: a per-phrase memo, the text index, and
    /// finally the message file (which is then indexed). All three are keyed
    /// by the file's current stamp, so they agree with parsing the file.
    pub fn text_contains(&mut self, copy_ids: &[i64], needles: &[String]) -> Option<bool> {
        let (id, path, stamp) = self.current_file(copy_ids)?;
        let mut unknown = Vec::new();
        for n in needles {
            let memo = self.probe_memo.get(n).and_then(|m| m.get(&id));
            match memo.filter(|(s, _)| *s == stamp).map(|(_, v)| *v) {
                Some(None) => return None,
                Some(Some(true)) => return Some(true),
                Some(Some(false)) => {}
                None => unknown.push(n),
            }
        }
        if unknown.is_empty() {
            return Some(false);
        }
        if self.probe_memo.len() + unknown.len() > MAX_MEMO_PHRASES {
            self.probe_memo.clear();
        }
        // A phrase seen for the first time: answer it for every indexed
        // message in one scan instead of one query per message.
        for n in &unknown {
            if !self.probe_memo.contains_key(*n)
                && let Some(i) = &mut self.index
            {
                let all = i.scan_contains(n);
                let memo = self.probe_memo.entry((*n).clone()).or_default();
                memo.extend(all.into_iter().map(|(id, stamp, hit)| (id, (stamp, hit))));
            }
        }
        // Re-check against the fresh memo; anything still unknown is a miss.
        let mut still_unknown = Vec::new();
        for n in unknown {
            match self
                .probe_memo
                .get(n)
                .and_then(|m| m.get(&id))
                .filter(|(s, _)| *s == stamp)
            {
                Some((_, None)) => return None,
                Some((_, Some(true))) => return Some(true),
                Some((_, Some(false))) => {}
                None => still_unknown.push(n),
            }
        }
        let unknown = still_unknown;
        if unknown.is_empty() {
            return Some(false);
        }
        let mut text: Option<Option<String>> = None; // parsed lazily on an index miss
        let mut answer = Some(false);
        for n in unknown {
            let hit = match self.index.as_ref().and_then(|i| i.probe(id, stamp, n)) {
                Some(v) => v,
                None => {
                    let t = text.get_or_insert_with(|| self.parse_and_index(id, stamp, &path));
                    t.as_ref().map(|t| t.contains(n.as_str()))
                }
            };
            self.probe_memo
                .entry(n.clone())
                .or_default()
                .insert(id, (stamp, hit));
            match hit {
                None => return None,
                Some(true) => answer = Some(true),
                Some(false) => {}
            }
        }
        answer
    }

    /// The message file of the first copy that has one, with its stamp.
    fn current_file(&mut self, copy_ids: &[i64]) -> Option<FileStamp> {
        let key = *copy_ids.first()?;
        if let Some(hit) = self.pass_stamps.as_ref().and_then(|m| m.get(&key)) {
            return hit.clone();
        }
        let found = copy_ids.iter().find_map(|&id| {
            self.emlx_file(id).map(|(p, m)| {
                let stamp = index::stamp(&p, &m);
                (id, p, stamp)
            })
        });
        if let Some(m) = &mut self.pass_stamps {
            m.insert(key, found.clone());
        }
        found
    }

    /// Start / end a bulk pass (a preview run): file stamps are taken once
    /// per message for the duration of the pass.
    pub fn begin_pass(&mut self) {
        self.pass_stamps = Some(HashMap::new());
    }

    pub fn end_pass(&mut self) {
        self.pass_stamps = None;
    }

    /// Index every message whose text isn't indexed yet (or changed).
    /// Returns how many files were parsed. Stops early when `stop()` is true.
    pub fn warm_index(&mut self, stop: &dyn Fn() -> bool) -> usize {
        let Some(index) = &mut self.index else {
            return 0;
        };
        let known = index.stamps();
        let start = self.file_reads;
        let envelopes = self.envelopes.clone();
        for (n, env) in envelopes.iter().enumerate() {
            if n % 256 == 0 && stop() {
                break;
            }
            let Some((id, path, meta)) = env
                .copy_ids
                .iter()
                .find_map(|&id| self.emlx_file(id).map(|(p, m)| (id, p, m)))
            else {
                continue;
            };
            let stamp = index::stamp(&path, &meta);
            if known.get(&id) != Some(&stamp) {
                self.parse_and_index(id, stamp, &path);
            }
        }
        self.flush_index();
        self.file_reads - start
    }

    fn parse_and_index(&mut self, id: i64, stamp: i64, path: &Path) -> Option<String> {
        self.file_reads += 1;
        let text = std::fs::read(path)
            .ok()
            .and_then(|raw| parse_emlx(&raw))
            .map(|c| c.searchable.to_lowercase());
        if let Some(i) = &mut self.index {
            i.put(id, stamp, text.as_deref());
        }
        text
    }

    pub fn content(&mut self, copy_ids: &[i64]) -> Result<Content> {
        let path = copy_ids
            .iter()
            .find_map(|&id| self.emlx_path(id))
            .ok_or_else(|| anyhow!("message file not downloaded"))?;
        let raw = std::fs::read(&path)?;
        let mut c = parse_emlx(&raw).ok_or_else(|| anyhow!("unparseable message"))?;
        attach_stored_files(&mut c.attachments, &path);
        c.path = path;
        Ok(c)
    }

    /// Bytes of attachment `index` of a message.
    pub fn attachment_bytes(
        &mut self,
        copy_ids: &[i64],
        index: usize,
    ) -> Result<(Attachment, Vec<u8>)> {
        let c = self.content(copy_ids)?;
        let a = c
            .attachments
            .get(index)
            .cloned()
            .ok_or_else(|| anyhow!("no attachment with index {index}"))?;
        let bytes = match &a.source {
            AttachmentSource::File(p) => std::fs::read(p)?,
            AttachmentSource::Inline(n) => {
                let raw = std::fs::read(&c.path)?;
                let body = emlx_message(&raw).ok_or_else(|| anyhow!("unparseable message"))?;
                let msg = mail_parser::MessageParser::default()
                    .parse(body)
                    .ok_or_else(|| anyhow!("unparseable message"))?;
                msg.attachment(*n)
                    .ok_or_else(|| anyhow!("attachment part missing"))?
                    .contents()
                    .to_vec()
            }
            AttachmentSource::Missing => {
                return Err(anyhow!(
                    "this attachment has not been downloaded by Apple Mail"
                ));
            }
        };
        Ok((a, bytes))
    }
}

/// Link attachment placeholders of a `.partial.emlx` to the files Mail keeps
/// in `…/Attachments/<id>/<part>/<name>` (sibling of the `Messages` dir).
fn attach_stored_files(attachments: &mut Vec<Attachment>, emlx: &Path) {
    let Some(id) = emlx
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split('.').next())
    else {
        return;
    };
    let Some(data_dir) = emlx.parent().and_then(Path::parent) else {
        return;
    };
    let dir = data_dir.join("Attachments").join(id);
    let Ok(parts) = std::fs::read_dir(&dir) else {
        return;
    };
    // (part number, file) sorted by MIME part number, e.g. 2 < 1.10 < 3.
    let mut files: Vec<(Vec<u32>, PathBuf)> = parts
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .flat_map(|part| {
            let key: Vec<u32> = part
                .file_name()
                .to_string_lossy()
                .split('.')
                .filter_map(|n| n.parse().ok())
                .collect();
            std::fs::read_dir(part.path())
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .map(move |p| (key.clone(), p))
        })
        .collect();
    files.sort();
    let mut files: Vec<Option<PathBuf>> = files.into_iter().map(|(_, p)| Some(p)).collect();
    let file_name = |p: &PathBuf| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    // First pass: match placeholders by file name; second: by order.
    for exact in [true, false] {
        for a in attachments.iter_mut().filter(|a| !a.available()) {
            let slot = files
                .iter_mut()
                .find(|f| f.as_ref().is_some_and(|p| !exact || file_name(p) == a.name));
            if let Some(slot) = slot {
                let p = slot.take().unwrap();
                a.size = std::fs::metadata(&p).ok().map(|m| m.len());
                a.source = AttachmentSource::File(p);
            }
        }
    }
    for p in files.into_iter().flatten() {
        attachments.push(Attachment {
            name: file_name(&p),
            mime: mime_from_name(&file_name(&p)).to_string(),
            size: std::fs::metadata(&p).ok().map(|m| m.len()),
            source: AttachmentSource::File(p),
        });
    }
}

pub(crate) fn mime_from_name(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        _ => "application/octet-stream",
    }
}

fn load_envelopes(db_path: &Path) -> Result<Vec<Envelope>> {
    let uri = format!("file:{}?mode=ro", db_path.display());
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("opening Envelope Index")?;
    conn.busy_timeout(Duration::from_secs(5))?;

    let mut recipients: HashMap<i64, Vec<String>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT r.message, a.address FROM recipients r JOIN addresses a ON a.ROWID = r.address",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (m, a) = row?;
        recipients.entry(m).or_default().push(a);
    }
    // Optional: absent in minimal stores (tests).
    let with_attachments: std::collections::HashSet<i64> = conn
        .prepare("SELECT DISTINCT message FROM attachments")
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, i64>(0))
                .map(|rows| rows.filter_map(Result::ok).collect())
        })
        .unwrap_or_default();

    let mut stmt = conn.prepare(
        "SELECT m.ROWID, m.global_message_id, m.conversation_id, mb.url,
                COALESCE(a.address, ''), COALESCE(a.comment, ''),
                COALESCE(m.subject_prefix, '') || COALESCE(s.subject, ''),
                COALESCE(su.summary, ''), COALESCE(m.date_received, 0), m.read, m.flagged
         FROM messages m
         JOIN mailboxes mb ON mb.ROWID = m.mailbox
         LEFT JOIN addresses a ON a.ROWID = m.sender
         LEFT JOIN subjects s ON s.ROWID = m.subject
         LEFT JOIN summaries su ON su.ROWID = m.summary
         WHERE m.deleted = 0
         ORDER BY m.date_received DESC, m.ROWID DESC",
    )?;
    let mut index: HashMap<i64, usize> = HashMap::new();
    let mut out: Vec<Envelope> = Vec::new();
    let rows = stmt.query_map([], |r| {
        let id: i64 = r.get(0)?;
        Ok(Envelope {
            id,
            global_id: r.get(1)?,
            copy_ids: vec![id],
            conversation_id: r.get(2)?,
            mailboxes: vec![mailbox_name(&r.get::<_, String>(3)?)],
            from_address: r.get(4)?,
            from_name: r.get(5)?,
            recipients: vec![],
            subject: r.get(6)?,
            snippet: r.get(7)?,
            date_received: r.get(8)?,
            read: r.get::<_, i64>(9)? != 0,
            flagged: r.get::<_, i64>(10)? != 0,
            has_attachments: false,
        })
    })?;
    for row in rows {
        let mut e = row?;
        let recips = recipients.remove(&e.id).unwrap_or_default();
        // One message can have several copies (Gmail labels): merge them so
        // the policy sees every mailbox the message lives in.
        if let Some(&i) = index.get(&e.global_id) {
            let first = &mut out[i];
            first.mailboxes.append(&mut e.mailboxes);
            first.copy_ids.push(e.id);
            first.has_attachments |= with_attachments.contains(&e.id);
            for r in recips {
                if !first.recipients.contains(&r) {
                    first.recipients.push(r);
                }
            }
            continue;
        }
        e.recipients = recips;
        e.has_attachments = with_attachments.contains(&e.id);
        index.insert(e.global_id, out.len());
        out.push(e);
    }
    Ok(out)
}

/// `imap://<account-uuid>/%5BGmail%5D/All%20Mail` -> `[Gmail]/All Mail`.
fn mailbox_name(url: &str) -> String {
    let path = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let path = path.split_once('/').map(|(_, p)| p).unwrap_or("");
    percent_decode(path)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn scan_emlx(root: &Path) -> HashMap<i64, PathBuf> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_str()?;
            let stem = name.strip_suffix(".emlx")?;
            let stem = stem.strip_suffix(".partial").unwrap_or(stem);
            Some((stem.parse::<i64>().ok()?, e.into_path()))
        })
        .collect()
}

/// `.emlx` = "<byte count>\n" + RFC 822 message + XML plist.
fn emlx_message(raw: &[u8]) -> Option<&[u8]> {
    let nl = raw.iter().position(|&c| c == b'\n')?;
    let len: usize = std::str::from_utf8(&raw[..nl]).ok()?.trim().parse().ok()?;
    raw.get(nl + 1..(nl + 1 + len).min(raw.len()))
}

fn parse_emlx(raw: &[u8]) -> Option<Content> {
    parse_rfc822(emlx_message(raw)?)
}

pub(crate) fn parse_rfc822(raw: &[u8]) -> Option<Content> {
    use mail_parser::MimeHeaders;
    let msg = mail_parser::MessageParser::default().parse(raw)?;
    let list = |l: Option<&mail_parser::Address>| -> Vec<(String, String)> {
        l.map(|l| {
            l.iter()
                .map(|m| {
                    (
                        m.name().unwrap_or("").to_string(),
                        m.address().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
    };
    let text = (0..)
        .map_while(|i| msg.body_text(i))
        .collect::<Vec<_>>()
        .join("\n\n");
    let html_text = (0..)
        .map_while(|i| msg.body_html(i))
        .map(|h| mail_parser::decoders::html::html_to_text(&h))
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(Content {
        to: list(msg.to()),
        cc: list(msg.cc()),
        searchable: format!("{text}\n\n{html_text}"),
        text,
        attachments: msg
            .attachments()
            .enumerate()
            .map(|(i, a)| {
                let name = a.attachment_name().unwrap_or("attachment").to_string();
                let mime = a
                    .content_type()
                    .map(|c| match c.subtype() {
                        Some(sub) => format!("{}/{}", c.ctype(), sub),
                        None => c.ctype().to_string(),
                    })
                    .unwrap_or_else(|| mime_from_name(&name).to_string())
                    .to_ascii_lowercase();
                let len = a.contents().len();
                Attachment {
                    // Placeholders in .partial.emlx files have an empty body.
                    source: if len > 0 {
                        AttachmentSource::Inline(i as u32)
                    } else {
                        AttachmentSource::Missing
                    },
                    size: (len > 0).then_some(len as u64),
                    name,
                    mime,
                }
            })
            .collect(),
        path: PathBuf::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searchable_includes_html_only_text() {
        // Plain-text and HTML versions differ: the keyword is only in the HTML signature.
        let raw = concat!(
            "From: g@acme.com\r\nTo: me@x.com\r\nSubject: Hi\r\n",
            "Content-Type: multipart/alternative; boundary=\"b\"\r\n\r\n",
            "--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBonjour\r\n",
            "--b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>Bonjour</p><p>L&#39;&eacute;quipe <b>Beanstock</b></p>\r\n",
            "--b--\r\n",
        );
        let c = parse_rfc822(raw.as_bytes()).unwrap();
        assert!(!c.text.contains("Beanstock"));
        assert!(c.searchable.contains("Beanstock"));
    }

    #[test]
    fn mailbox_urls() {
        assert_eq!(
            mailbox_name("imap://ABC/%5BGmail%5D/All%20Mail"),
            "[Gmail]/All Mail"
        );
        assert_eq!(mailbox_name("imap://ABC/INBOX"), "INBOX");
        assert_eq!(mailbox_name("local://ABC/100%"), "100%");
    }

    #[test]
    fn emlx_roundtrip() {
        let msg = "From: Ann <ann@acme.com>\r\nTo: me@x.com\r\nSubject: Hi\r\n\r\nHello there\r\n";
        let raw = format!("{}\n{}<?xml version=\"1.0\"?><plist/>", msg.len(), msg);
        let c = parse_emlx(raw.as_bytes()).unwrap();
        assert_eq!(c.to[0].1, "me@x.com");
        assert!(c.text.contains("Hello there"));
        assert!(!c.text.contains("plist"));
    }
}
