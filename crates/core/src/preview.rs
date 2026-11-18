//! Dry-run a (possibly unsaved) policy against the local mail store, for the
//! editor. Shows the *user* what the assistant would be able to see, what it
//! would not, and why.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use crate::gateway::{MessageView, display_mailbox, render_view};
use crate::matcher::{Explanation, LazyBody, Matcher, Verdict};
use crate::policy::Policy;
use crate::store::{Envelope, Store};

/// One message as the editor lists it.
#[derive(Debug, Clone)]
pub struct PreviewRow {
    pub id: i64,
    pub date: String,
    pub from_name: String,
    pub from_address: String,
    pub subject: String,
    pub mailbox: String,
    pub attachments: bool,
    pub verdict: Verdict,
    /// Bit `i` set: enabled allow rule `i` matches (rules 0..64).
    pub allow_hits: u64,
    /// Bit `i` set: enabled deny rule `i` matches.
    pub deny_hits: u64,
}

impl PreviewRow {
    pub fn visible(&self) -> bool {
        self.verdict.is_visible()
    }

    pub fn from_display(&self) -> &str {
        if self.from_name.trim().is_empty() {
            &self.from_address
        } else {
            &self.from_name
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PreviewReport {
    pub total: usize,
    pub visible: usize,
    pub denied: usize,
    /// Excluded mailboxes or older than `since`.
    pub excluded: usize,
    /// Message files parsed (not served from the text index).
    pub body_reads: usize,
    /// Every message, newest first.
    pub rows: Arc<Vec<PreviewRow>>,
    /// Messages each allow / deny rule matches (outside excluded mailboxes).
    pub allow_counts: Vec<usize>,
    pub deny_counts: Vec<usize>,
    pub cancelled: bool,
}

pub struct Preview {
    store: Store,
}

impl Preview {
    pub fn open() -> Result<Self> {
        Ok(Self {
            store: Store::open_default()?,
        })
    }

    pub fn total(&self) -> usize {
        self.store.envelopes().len()
    }

    /// Evaluate `policy` against every message (newest first), reporting
    /// progress as `(scanned, total)`.
    pub fn run(
        &mut self,
        policy: &Policy,
        cancel: &AtomicBool,
        progress: &dyn Fn(usize, usize),
    ) -> Result<PreviewReport> {
        self.store.refresh()?;
        let envelopes = self.store.envelopes().to_vec();
        let matcher = Matcher::new(policy);
        let mut r = PreviewReport {
            total: envelopes.len(),
            allow_counts: vec![0; policy.allow.len()],
            deny_counts: vec![0; policy.deny.len()],
            ..Default::default()
        };
        let mut rows = Vec::with_capacity(envelopes.len());
        let reads_at_start = self.store.file_reads();
        self.store.begin_pass();
        for (i, env) in envelopes.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                r.cancelled = true;
                break;
            }
            let store = &mut self.store;
            let mut body = LazyBody::new(|n| store.text_contains(&env.copy_ids, n));
            let verdict = matcher.evaluate(env, &mut body);
            let (allow_hits, deny_hits) = if verdict == Verdict::Excluded {
                (0, 0)
            } else {
                matcher.rule_hits(env, &mut body)
            };
            drop(body);
            match verdict {
                Verdict::Allowed(_) => r.visible += 1,
                Verdict::Denied(_) => r.denied += 1,
                Verdict::Excluded => r.excluded += 1,
                Verdict::NoMatch => {}
            }
            for (bit, count) in r.allow_counts.iter_mut().enumerate().take(64) {
                *count += usize::from(allow_hits & (1 << bit) != 0);
            }
            for (bit, count) in r.deny_counts.iter_mut().enumerate().take(64) {
                *count += usize::from(deny_hits & (1 << bit) != 0);
            }
            rows.push(row(env, verdict, allow_hits, deny_hits));
            if i % 2000 == 0 {
                progress(i, envelopes.len());
            }
        }
        self.store.end_pass();
        r.body_reads = self.store.file_reads() - reads_at_start;
        r.rows = Arc::new(rows);
        self.store.flush_index();
        progress(envelopes.len(), envelopes.len());
        Ok(r)
    }

    fn envelope(&mut self, id: i64) -> Option<Envelope> {
        let _ = self.store.refresh();
        self.store.envelopes().iter().find(|e| e.id == id).cloned()
    }

    /// Why `policy` shows or hides message `id`.
    pub fn explain(&mut self, policy: &Policy, id: i64) -> Option<Explanation> {
        let env = self.envelope(id)?;
        let store = &mut self.store;
        let mut body = LazyBody::new(|n| store.text_contains(&env.copy_ids, n));
        Some(Matcher::new(policy).explain(&env, &mut body))
    }

    /// The message exactly as the assistant would receive it from `get_email`
    /// under `policy` (whether or not `policy` makes it visible).
    pub fn as_claude_sees_it(&mut self, policy: &Policy, id: i64) -> Option<MessageView> {
        let env = self.envelope(id)?;
        Some(render_view(&mut self.store, &policy.settings, &env))
    }
}

fn row(env: &Envelope, verdict: Verdict, allow_hits: u64, deny_hits: u64) -> PreviewRow {
    PreviewRow {
        id: env.id,
        date: chrono::DateTime::from_timestamp(env.date_received, 0)
            .map(|d| {
                d.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default(),
        from_name: env.from_name.clone(),
        from_address: env.from_address.clone(),
        subject: env.subject.clone(),
        mailbox: display_mailbox(&env.mailboxes),
        attachments: env.has_attachments,
        verdict,
        allow_hits,
        deny_hits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Rule;

    /// rule_hits must agree with evaluate(): visible <=> some allow rule hits
    /// and no deny rule hits (outside excluded mail).
    #[test]
    fn rule_hits_agree_with_verdicts() {
        let env = |from: &str, subject: &str, mailbox: &str| Envelope {
            id: 1,
            global_id: 1,
            copy_ids: vec![1],
            conversation_id: 0,
            mailboxes: vec![mailbox.into()],
            from_address: from.into(),
            from_name: String::new(),
            recipients: vec!["me@x.com".into()],
            subject: subject.into(),
            snippet: String::new(),
            date_received: 1_700_000_000,
            read: false,
            flagged: false,
            has_attachments: false,
        };
        let rule = |f: fn(&mut Rule)| {
            let mut r = Rule::default();
            f(&mut r);
            r
        };
        let policy = Policy {
            allow: vec![
                rule(|r| r.from = vec!["acme.com".into()]),
                rule(|r| r.body_contains = vec!["invoice".into()]),
                rule(|r| {
                    r.subject_contains = vec!["x".into()];
                    r.enabled = false;
                }),
            ],
            deny: vec![rule(|r| r.subject_contains = vec!["secret".into()])],
            ..Default::default()
        };
        let m = Matcher::new(&policy);
        for e in [
            env("a@acme.com", "hi", "INBOX"),
            env("a@acme.com", "secret plan", "INBOX"),
            env("b@other.com", "x", "INBOX"),
            env("a@acme.com", "hi", "Spam"),
        ] {
            for text in [Some("an invoice".to_string()), Some("nothing".into()), None] {
                let v = m.evaluate(&e, &mut LazyBody::known(text.clone()));
                let (a, d) = m.rule_hits(&e, &mut LazyBody::known(text));
                if v == Verdict::Excluded {
                    continue;
                }
                assert_eq!(
                    v.is_visible(),
                    a != 0 && d == 0,
                    "{:?} {v:?} {a:b} {d:b}",
                    e.subject
                );
                assert_eq!(a & 0b100, 0, "disabled rule never hits");
            }
        }
    }
}
