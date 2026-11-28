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
mod warmer;

pub use gateway::{Gateway, SearchQuery};
pub use matcher::{CondState, Explanation, RuleExplanation, Verdict};
pub use policy::{Policy, Rule, Settings};
pub use preview::{Preview, PreviewReport, PreviewRow};
pub use store::Envelope;

/// Keep the text index filled in the background. See [`warmer`] for what a
/// pass costs; only one process warms at a time.
pub fn spawn_index_warmer(interval: std::time::Duration) -> std::thread::JoinHandle<()> {
    warmer::spawn(interval)
}
