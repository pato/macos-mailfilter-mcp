//! Dry-run a (possibly unsaved) policy against the local mail store, for the
//! editor. Shows the *user* what the assistant would be able to see.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use crate::gateway::{display_mailbox, format_date};
use crate::matcher::{LazyBody, Matcher, Verdict};
use crate::policy::Policy;
use crate::store::Store;

const MAX_ROWS: usize = 2000;

#[derive(Debug, Clone)]
pub struct PreviewRow {
    pub id: i64,
    pub date: String,
    pub from: String,
    pub subject: String,
    pub mailbox: String,
    pub verdict: Verdict,
}

#[derive(Debug, Clone, Default)]
pub struct PreviewReport {
    pub scanned: usize,
    pub total: usize,
    pub visible: usize,
    pub denied: usize,
    /// Message files parsed (not served from the text index).
    pub body_reads: usize,
    /// Visible and denied messages, newest first (capped).
    pub rows: Vec<PreviewRow>,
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
        progress: &dyn Fn(&PreviewReport),
    ) -> Result<PreviewReport> {
        self.store.refresh()?;
        let envelopes = self.store.envelopes().to_vec();
        let matcher = Matcher::new(policy);
        let mut r = PreviewReport {
            total: envelopes.len(),
            ..Default::default()
        };
        let reads_at_start = self.store.file_reads();
        for (i, env) in envelopes.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                r.cancelled = true;
                break;
            }
            let store = &mut self.store;
            let mut body = LazyBody::new(|n| store.text_contains(&env.copy_ids, n));
            let verdict = matcher.evaluate(env, &mut body);
            drop(body);
            match verdict {
                Verdict::Allowed(_) => r.visible += 1,
                Verdict::Denied(_) => r.denied += 1,
                _ => {}
            }
            if matches!(verdict, Verdict::Allowed(_) | Verdict::Denied(_))
                && r.rows.len() < MAX_ROWS
            {
                r.rows.push(PreviewRow {
                    id: env.id,
                    date: format_date(env.date_received),
                    from: if env.from_name.is_empty() {
                        env.from_address.clone()
                    } else {
                        format!("{} <{}>", env.from_name, env.from_address)
                    },
                    subject: env.subject.clone(),
                    mailbox: display_mailbox(&env.mailboxes),
                    verdict,
                });
            }
            r.scanned = i + 1;
            r.body_reads = self.store.file_reads() - reads_at_start;
            if i % 500 == 0 {
                progress(&r);
            }
        }
        self.store.flush_index();
        progress(&r);
        Ok(r)
    }
}
