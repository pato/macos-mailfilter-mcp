//! Policy-enforced, read-only access to Apple Mail.
//!
//! The raw store is private to this crate. Consumers get either:
//! * [`Gateway`]: what the assistant sees, with the policy applied on every call;
//! * [`Preview`]: for the policy editor, to test a draft policy on your mail.

pub mod gateway;
pub mod index;
pub mod matcher;
pub mod policy;
pub mod preview;
mod store;

pub use gateway::{Gateway, SearchQuery};
pub use matcher::{CondState, Explanation, RuleExplanation, Verdict};
pub use policy::{Policy, Rule, Settings};
pub use preview::{Preview, PreviewReport, PreviewRow};
pub use store::Envelope;

/// Keep the text index filled in the background: index all mail once, then
/// pick up new or changed messages every `interval`. Errors are logged and
/// retried; indexing never affects what is visible, only how fast it is.
pub fn spawn_index_warmer(interval: std::time::Duration) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        loop {
            match store::Store::open_default() {
                Ok(mut s) => {
                    let t = std::time::Instant::now();
                    let n = s.warm_index(&|| false);
                    if n > 0 {
                        eprintln!(
                            "mailfilter: indexed {n} messages in {:.1}s",
                            t.elapsed().as_secs_f64()
                        );
                    }
                }
                Err(e) => eprintln!("mailfilter: index warm-up skipped: {e:#}"),
            }
            std::thread::sleep(interval);
        }
    })
}
