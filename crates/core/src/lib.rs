//! Policy-enforced, read-only access to Apple Mail.
//!
//! The raw store is private to this crate. Consumers get either:
//! * [`Gateway`]: what the assistant sees, with the policy applied on every call;
//! * [`Preview`]: for the policy editor, to test a draft policy on your mail.

pub mod gateway;
pub mod matcher;
pub mod policy;
pub mod preview;
mod store;

pub use gateway::{Gateway, SearchQuery};
pub use matcher::Verdict;
pub use policy::{Policy, Rule, Settings};
pub use preview::{Preview, PreviewRow};
pub use store::Envelope;
