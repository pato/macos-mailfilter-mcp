//! Pure policy evaluation. No I/O: the body is supplied lazily by the caller.

use crate::policy::{Policy, Rule, active};
use crate::store::Envelope;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Visible because of allow rule at this index.
    Allowed(usize),
    /// Hidden by deny rule at this index.
    Denied(usize),
    /// Hidden: excluded mailbox or before `since`.
    Excluded,
    /// Hidden: no allow rule matched.
    NoMatch,
}

impl Verdict {
    pub fn is_visible(&self) -> bool {
        matches!(self, Verdict::Allowed(_))
    }
}

/// Lazy access to a message's text, as "does it contain any of these
/// (lowercased) phrases?". `None` = text unavailable, in which case body
/// conditions fail closed (allow rules don't match, deny rules do).
/// `probe(needles)` -> contains any? (`None` = text unavailable).
type Probe<'a> = Box<dyn FnMut(&[String]) -> Option<bool> + 'a>;

pub struct LazyBody<'a> {
    probe: Probe<'a>,
    used: bool,
}

impl<'a> LazyBody<'a> {
    /// `probe(needles)`: whether the lowercased message text contains any of
    /// `needles` (already lowercased), or `None` if the text is unavailable.
    pub fn new(probe: impl FnMut(&[String]) -> Option<bool> + 'a) -> Self {
        Self {
            probe: Box::new(probe),
            used: false,
        }
    }

    pub fn known(text: Option<String>) -> Self {
        let text = text.map(|t| t.to_lowercase());
        Self::new(move |needles| {
            text.as_ref()
                .map(|t| needles.iter().any(|n| t.contains(n.as_str())))
        })
    }

    pub(crate) fn contains_any(&mut self, needles: &[String]) -> Option<bool> {
        self.used = true;
        (self.probe)(needles)
    }

    /// Whether the text was consulted (verdicts that depend on it are cached).
    pub fn was_loaded(&self) -> bool {
        self.used
    }
}

/// Precomputed per-policy values.
pub struct Matcher<'p> {
    policy: &'p Policy,
    since: i64,
    excluded: Vec<String>,
}

impl<'p> Matcher<'p> {
    pub fn new(policy: &'p Policy) -> Self {
        Self {
            policy,
            // An invalid date is treated as "the far future": nothing visible.
            since: policy.since_timestamp().unwrap_or(i64::MAX),
            excluded: active(&policy.settings.excluded_mailboxes)
                .map(str::to_lowercase)
                .collect(),
        }
    }

    pub fn mailbox_excluded(&self, mailbox: &str) -> bool {
        let full = mailbox.to_lowercase();
        let last = full.rsplit('/').next().unwrap_or(&full);
        self.excluded.iter().any(|e| *e == full || e == last)
    }

    /// Excluded if *any* copy of the message is in an excluded mailbox.
    pub fn excluded(&self, env: &Envelope) -> bool {
        env.date_received < self.since || env.mailboxes.iter().any(|m| self.mailbox_excluded(m))
    }

    pub fn evaluate(&self, env: &Envelope, body: &mut LazyBody) -> Verdict {
        if self.excluded(env) {
            return Verdict::Excluded;
        }
        // Check header-only rules first so the body is read only when needed.
        let allowed = first_match(&self.policy.allow, env, body);
        let Some(allow_idx) = allowed else {
            return Verdict::NoMatch;
        };
        for (i, rule) in self.policy.deny.iter().enumerate() {
            if rule.enabled && rule_matches(rule, env, body, true) {
                return Verdict::Denied(i);
            }
        }
        Verdict::Allowed(allow_idx)
    }

    /// Which enabled rules match, as bitmasks over rule indices (rules past
    /// index 63 are not reported). Used for per-rule counts and filtering in
    /// the editor; visibility is always decided by [`Self::evaluate`].
    pub fn rule_hits(&self, env: &Envelope, body: &mut LazyBody) -> (u64, u64) {
        let mask = |rules: &[Rule], unavailable: bool, body: &mut LazyBody| {
            rules.iter().enumerate().take(64).fold(0u64, |m, (i, r)| {
                if r.enabled && rule_matches(r, env, body, unavailable) {
                    m | (1 << i)
                } else {
                    m
                }
            })
        };
        (
            mask(&self.policy.allow, false, body),
            mask(&self.policy.deny, true, body),
        )
    }

    /// A per-condition account of how the policy treats this message.
    pub fn explain(&self, env: &Envelope, body: &mut LazyBody) -> Explanation {
        let verdict = self.evaluate(env, body);
        let excluded_reason = if env.date_received < self.since {
            Some(format!(
                "Received before {}",
                self.policy.settings.since.trim()
            ))
        } else {
            env.mailboxes
                .iter()
                .find(|m| self.mailbox_excluded(m))
                .map(|m| format!("In excluded mailbox \"{m}\""))
        };
        let explain_rules = |rules: &[Rule], deny: bool, body: &mut LazyBody| {
            rules
                .iter()
                .enumerate()
                .map(|(index, r)| explain_rule(r, index, deny, env, body))
                .collect()
        };
        Explanation {
            verdict,
            excluded_reason,
            allow: explain_rules(&self.policy.allow, false, body),
            deny: explain_rules(&self.policy.deny, true, body),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CondState {
    Pass,
    Fail,
    /// The message text could not be read.
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct CondResult {
    /// "From", "To / Cc", "Subject", "Text".
    pub field: &'static str,
    pub values: Vec<String>,
    pub state: CondState,
}

#[derive(Debug, Clone)]
pub struct RuleExplanation {
    pub index: usize,
    pub name: String,
    pub enabled: bool,
    pub matched: bool,
    pub conditions: Vec<CondResult>,
}

#[derive(Debug, Clone)]
pub struct Explanation {
    pub verdict: Verdict,
    pub excluded_reason: Option<String>,
    pub allow: Vec<RuleExplanation>,
    pub deny: Vec<RuleExplanation>,
}

fn explain_rule(
    rule: &Rule,
    index: usize,
    deny: bool,
    env: &Envelope,
    body: &mut LazyBody,
) -> RuleExplanation {
    let mut conditions = Vec::new();
    let mut push = |field, values: &[String], state| {
        let values: Vec<String> = active(values).map(String::from).collect();
        if !values.is_empty() {
            conditions.push(CondResult {
                field,
                values,
                state,
            });
        }
    };
    let pass = |b: bool| if b { CondState::Pass } else { CondState::Fail };
    push(
        "From",
        &rule.from,
        pass(active(&rule.from).any(|p| address_matches(p, &env.from_address))),
    );
    push(
        "To / Cc",
        &rule.to,
        pass(active(&rule.to).any(|p| env.recipients.iter().any(|r| address_matches(p, r)))),
    );
    push(
        "Subject",
        &rule.subject_contains,
        pass(active(&rule.subject_contains).any(|s| contains_ci(&env.subject, s))),
    );
    if rule.needs_body() {
        let needles: Vec<String> = active(&rule.body_contains).map(str::to_lowercase).collect();
        let state = match body.contains_any(&needles) {
            Some(b) => pass(b),
            None => CondState::Unavailable,
        };
        push("Text", &rule.body_contains, state);
    }
    RuleExplanation {
        index,
        name: rule.name.clone(),
        enabled: rule.enabled,
        matched: rule.enabled && rule_matches(rule, env, body, deny),
        conditions,
    }
}

fn first_match(rules: &[Rule], env: &Envelope, body: &mut LazyBody) -> Option<usize> {
    let enabled = || rules.iter().enumerate().filter(|(_, r)| r.enabled);
    enabled()
        .filter(|(_, r)| !r.needs_body())
        .chain(enabled().filter(|(_, r)| r.needs_body()))
        .find(|(_, r)| rule_matches(r, env, body, false))
        .map(|(i, _)| i)
}

/// `body_unavailable_matches`: what a body condition evaluates to when the
/// body cannot be read. False for allow rules, true for deny rules, so a
/// missing body never makes more mail visible.
fn rule_matches(
    rule: &Rule,
    env: &Envelope,
    body: &mut LazyBody,
    body_unavailable_matches: bool,
) -> bool {
    if !rule.has_conditions() {
        return false;
    }
    let field = |values: &[String], test: &dyn Fn(&str) -> bool| {
        let mut it = active(values).peekable();
        it.peek().is_none() || it.any(test)
    };
    let ok = field(&rule.from, &|p| address_matches(p, &env.from_address))
        && field(&rule.to, &|p| {
            env.recipients.iter().any(|r| address_matches(p, r))
        })
        && field(&rule.subject_contains, &|s| contains_ci(&env.subject, s));
    if !ok || !rule.needs_body() {
        return ok;
    }
    let needles: Vec<String> = active(&rule.body_contains).map(str::to_lowercase).collect();
    body.contains_any(&needles)
        .unwrap_or(body_unavailable_matches)
}

pub fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Address pattern matching. `*`/`?` wildcards over the whole address; a
/// pattern without `@` (and without wildcards) is a domain, matching
/// `user@domain` and `user@sub.domain`.
pub fn address_matches(pattern: &str, address: &str) -> bool {
    let p = pattern.trim().to_lowercase();
    let a = address.trim().to_lowercase();
    if a.is_empty() || p.is_empty() {
        return false;
    }
    if !p.contains('@') && !p.contains('*') && !p.contains('?') {
        let domain = a.rsplit_once('@').map(|(_, d)| d).unwrap_or("");
        return domain == p || domain.ends_with(&format!(".{p}"));
    }
    wildcard(p.as_bytes(), a.as_bytes())
}

fn wildcard(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Settings;

    fn env(from: &str, to: &[&str], subject: &str, mailbox: &str) -> Envelope {
        Envelope {
            id: 1,
            global_id: 1,
            copy_ids: vec![1],
            conversation_id: 1,
            mailboxes: vec![mailbox.into()],
            from_address: from.into(),
            from_name: String::new(),
            recipients: to.iter().map(|s| s.to_string()).collect(),
            subject: subject.into(),
            snippet: String::new(),
            date_received: 1_700_000_000,
            read: false,
            flagged: false,
            has_attachments: false,
        }
    }

    fn rule(f: impl FnOnce(&mut Rule)) -> Rule {
        let mut r = Rule::default();
        f(&mut r);
        r
    }

    fn policy(allow: Vec<Rule>, deny: Vec<Rule>) -> Policy {
        Policy {
            settings: Settings::default(),
            allow,
            deny,
        }
    }

    fn eval(p: &Policy, e: &Envelope, body: Option<&str>) -> Verdict {
        Matcher::new(p).evaluate(e, &mut LazyBody::known(body.map(String::from)))
    }

    #[test]
    fn wildcards_and_domains() {
        assert!(address_matches("*@acme.com", "Bob@ACME.com"));
        assert!(!address_matches("*@acme.com", "bob@notacme.com"));
        assert!(address_matches("acme.com", "bob@mail.acme.com"));
        assert!(!address_matches("acme.com", "bob@evilacme.com"));
        assert!(address_matches("bob@acme.com", "bob@acme.com"));
        assert!(!address_matches("bob@acme.com", "bob@acme.com.evil"));
        assert!(address_matches("b?b@*.com", "bob@x.com"));
        assert!(!address_matches("", "bob@x.com"));
    }

    #[test]
    fn empty_policy_hides_everything() {
        let e = env("a@b.com", &[], "hi", "INBOX");
        assert_eq!(eval(&Policy::default(), &e, Some("x")), Verdict::NoMatch);
    }

    #[test]
    fn rule_without_conditions_matches_nothing() {
        let p = policy(
            vec![rule(|r| r.from = vec!["  ".into(), "".into()])],
            vec![],
        );
        assert_eq!(
            eval(&p, &env("a@b.com", &[], "hi", "INBOX"), None),
            Verdict::NoMatch
        );
    }

    #[test]
    fn fields_are_anded_entries_ored() {
        let p = policy(
            vec![rule(|r| {
                r.from = vec!["*@acme.com".into(), "*@globex.com".into()];
                r.subject_contains = vec!["invoice".into()];
            })],
            vec![],
        );
        assert!(eval(&p, &env("x@globex.com", &[], "Your INVOICE", "INBOX"), None).is_visible());
        assert!(!eval(&p, &env("x@globex.com", &[], "Hello", "INBOX"), None).is_visible());
        assert!(!eval(&p, &env("x@other.com", &[], "invoice", "INBOX"), None).is_visible());
    }

    #[test]
    fn deny_wins_and_disabled_rules_ignored() {
        let p = policy(
            vec![rule(|r| r.from = vec!["acme.com".into()])],
            vec![rule(|r| r.from = vec!["hr@acme.com".into()])],
        );
        assert_eq!(
            eval(&p, &env("hr@acme.com", &[], "", "INBOX"), None),
            Verdict::Denied(0)
        );
        let mut p2 = p.clone();
        p2.deny[0].enabled = false;
        assert!(eval(&p2, &env("hr@acme.com", &[], "", "INBOX"), None).is_visible());
        p2.allow[0].enabled = false;
        assert!(!eval(&p2, &env("hr@acme.com", &[], "", "INBOX"), None).is_visible());
    }

    #[test]
    fn recipients_and_body() {
        let p = policy(
            vec![rule(|r| {
                r.to = vec!["billing@me.com".into()];
                r.body_contains = vec!["Project-X".into()];
            })],
            vec![],
        );
        let e = env("a@b.com", &["other@me.com", "billing@me.com"], "", "INBOX");
        assert!(eval(&p, &e, Some("about project-x today")).is_visible());
        assert!(!eval(&p, &e, Some("nothing here")).is_visible());
        // Unreadable body: allow rule with body condition fails closed.
        assert!(!eval(&p, &e, None).is_visible());
    }

    #[test]
    fn unreadable_body_triggers_body_deny() {
        let p = policy(
            vec![rule(|r| r.from = vec!["acme.com".into()])],
            vec![rule(|r| r.body_contains = vec!["confidential".into()])],
        );
        let e = env("a@acme.com", &[], "", "INBOX");
        assert!(eval(&p, &e, Some("hello")).is_visible());
        assert!(!eval(&p, &e, Some("CONFIDENTIAL stuff")).is_visible());
        assert!(!eval(&p, &e, None).is_visible());
    }

    #[test]
    fn body_not_loaded_when_header_rule_decides() {
        let p = policy(vec![rule(|r| r.from = vec!["acme.com".into()])], vec![]);
        let e = env("a@acme.com", &[], "", "INBOX");
        let mut body = LazyBody::new(|_| panic!("body should not be read"));
        assert!(Matcher::new(&p).evaluate(&e, &mut body).is_visible());
    }

    #[test]
    fn excluded_mailboxes_and_since() {
        let mut p = policy(vec![rule(|r| r.from = vec!["acme.com".into()])], vec![]);
        assert_eq!(
            eval(&p, &env("a@acme.com", &[], "", "[Gmail]/Spam"), None),
            Verdict::Excluded
        );
        assert_eq!(
            eval(&p, &env("a@acme.com", &[], "", "trash"), None),
            Verdict::Excluded
        );
        p.settings.since = "2030-01-01".into();
        assert_eq!(
            eval(&p, &env("a@acme.com", &[], "", "INBOX"), None),
            Verdict::Excluded
        );
        p.settings.since = "garbage".into();
        assert_eq!(
            eval(&p, &env("a@acme.com", &[], "", "INBOX"), None),
            Verdict::Excluded
        );
    }
}
