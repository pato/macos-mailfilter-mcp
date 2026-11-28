//! Headless screenshots of the editor against a built-in demo mailbox (no
//! window, display or real mail needed):
//!
//! MAILFILTER_UI_SHOTS=$PWD/docs/screenshots \
//!   cargo test -p mailfilter-ui --release shots -- --ignored
//!
//! `editor.png` and `as-claude.png` are the README images; the others are for
//! reviewing UI changes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use egui_kittest::Harness;
use rusqlite::{Connection, params};

use crate::preview_panel::{ClaudeView, PreviewTab};
use crate::{App, Selection};

const DEMO_POLICY: &str = r#"
[settings]
excluded_mailboxes = ["Spam", "Junk", "Trash", "Deleted Messages", "Drafts"]
strip_quoted = true
show_attachment_names = true
attachment_content = true
attachment_types = ["image/*", "application/pdf"]
max_attachment_mb = 25

[[allow]]
name = "Home Agency"
from = ["homeagency.example"]

[[allow]]
name = "Insurance claims"
subject_contains = ["claim"]

[[allow]]
name = "Project Phoenix"
from = ["acme.example"]
body_contains = ["phoenix"]

[[deny]]
name = "Payroll"
from = ["payroll@acme.example"]
"#;

struct Msg {
    from: (&'static str, &'static str),
    subject: &'static str,
    body: &'static str,
    mailbox: i64,
    conversation: i64,
    attachment: Option<&'static str>,
}

const fn m(
    from: (&'static str, &'static str),
    subject: &'static str,
    body: &'static str,
    mailbox: i64,
    conversation: i64,
    attachment: Option<&'static str>,
) -> Msg {
    Msg {
        from,
        subject,
        body,
        mailbox,
        conversation,
        attachment,
    }
}

const AGENCY: (&str, &str) = ("gestion@homeagency.example", "Home Agency – Gestion");
const AGENCY_NOREPLY: (&str, &str) = ("no-reply@homeagency.example", "Home Agency");
const INSURER: (&str, &str) = ("claims@insureco.example", "InsureCo Claims");
const ALICE: (&str, &str) = ("alice@acme.example", "Alice Martin");
const PAYROLL: (&str, &str) = ("payroll@acme.example", "Acme Payroll");
const SHOP: (&str, &str) = ("news@shop.example", "Shop Newsletter");
const BOB: (&str, &str) = ("bob@friends.example", "Bob");
const SPAM: (&str, &str) = ("deals@spammy.example", "Deals!!");

/// Newest first. Mailboxes: 1 INBOX, 2 Archive, 3 [Gmail]/Spam.
const DEMO: &[Msg] = &[
    m(
        AGENCY,
        "Re: Water damage – works completed",
        "Hello,\n\nThe plumber finished the repairs this morning and the ceiling has been repainted.\nPlease find the final invoice attached; the remaining 15% is due on completion.\n\nKind regards,\nClaire\nHome Agency – Gestion\n\nOn Mon, 16 Nov 2026 at 09:12, you wrote:\n> Thanks, please confirm once the works are complete.",
        1,
        10,
        Some("Invoice 2231.pdf"),
    ),
    m(
        SHOP,
        "Black Friday starts now",
        "Up to 50% off everything.",
        1,
        20,
        None,
    ),
    m(BOB, "Weekend plans", "Hiking on Saturday?", 1, 21, None),
    m(
        INSURER,
        "Your claim #4471 has been updated",
        "Dear customer,\n\nAn expert visit is scheduled for 24 November between 9:00 and 12:00.\n\nInsureCo Claims",
        1,
        30,
        None,
    ),
    m(
        AGENCY,
        "Re: Water damage – works in progress",
        "Hello,\n\nAs requested, please transfer 40% of the quote to start the works.\n\nClaire",
        2,
        10,
        None,
    ),
    m(
        ALICE,
        "Re: Phoenix budget",
        "Hi,\n\nI updated the Phoenix budget with the new estimates, see the attachment.\n\nAlice",
        1,
        40,
        Some("Phoenix budget v3.pdf"),
    ),
    m(
        PAYROLL,
        "Payslip November",
        "Your payslip for November is available. Includes the Phoenix project bonus.",
        2,
        50,
        Some("Payslip-2026-11.pdf"),
    ),
    m(
        ALICE,
        "Lunch?",
        "Lunch on Thursday at the usual place?",
        2,
        41,
        None,
    ),
    m(
        AGENCY_NOREPLY,
        "Monthly statement – November",
        "Your monthly statement is available in your account.",
        1,
        60,
        Some("Statement-2026-11.pdf"),
    ),
    m(
        SPAM,
        "You WON a prize",
        "Claim your prize now!!!",
        3,
        70,
        None,
    ),
    m(
        AGENCY,
        "Tenant report – suspected leak",
        "Hello,\n\nThe tenant reports a suspected leak under the bathroom sink. Photos attached.\n\nClaire",
        1,
        11,
        Some("leak 1.jpeg"),
    ),
    m(
        INSURER,
        "Claim documents received",
        "We have received your documents for claim #4471.",
        2,
        30,
        None,
    ),
    m(
        SHOP,
        "Your weekly picks",
        "Handpicked for you.",
        2,
        22,
        None,
    ),
    m(
        ALICE,
        "Project Phoenix kickoff",
        "Hi all,\n\nKickoff for Phoenix is on Monday at 10:00. Agenda attached.\n\nAlice",
        2,
        42,
        Some("Agenda.pdf"),
    ),
    m(
        PAYROLL,
        "Payslip October",
        "Your payslip for October is available.",
        2,
        51,
        None,
    ),
    m(
        BOB,
        "Photos from the trip",
        "Here they are!",
        2,
        23,
        Some("IMG_2041.jpeg"),
    ),
    m(
        AGENCY_NOREPLY,
        "Monthly statement – October",
        "Your monthly statement is available in your account.",
        2,
        61,
        None,
    ),
    m(
        AGENCY,
        "Quote for plumbing repair",
        "Hello,\n\nPlease find the plumber's quote attached.\n\nClaire",
        2,
        12,
        Some("Devis 1331.pdf"),
    ),
    m(SPAM, "Act now", "Limited offer!!!", 3, 71, None),
    m(
        SHOP,
        "New arrivals",
        "Fresh styles for autumn.",
        2,
        24,
        None,
    ),
];

fn build_demo_store(root: &Path) {
    let data = root.join("MailData");
    let msgs = root.join("ACC/INBOX.mbox/X/Data/Messages");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&msgs).unwrap();
    let db = Connection::open(data.join("Envelope Index")).unwrap();
    db.execute_batch(
        "CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
         CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT, comment TEXT);
         CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
         CREATE TABLE summaries (ROWID INTEGER PRIMARY KEY, summary TEXT);
         CREATE TABLE recipients (ROWID INTEGER PRIMARY KEY, message INTEGER, address INTEGER, type INTEGER);
         CREATE TABLE attachments (ROWID INTEGER PRIMARY KEY, message INTEGER, attachment_id TEXT, name TEXT);
         CREATE TABLE messages (ROWID INTEGER PRIMARY KEY, global_message_id INTEGER, conversation_id INTEGER,
           mailbox INTEGER, sender INTEGER, subject_prefix TEXT, subject INTEGER, summary INTEGER,
           date_received INTEGER, read INTEGER, flagged INTEGER, deleted INTEGER);
         INSERT INTO mailboxes VALUES (1, 'imap://ACC/INBOX'), (2, 'imap://ACC/Archive'),
           (3, 'imap://ACC/%5BGmail%5D/Spam');
         INSERT INTO addresses VALUES (1, 'me@home.example', '');",
    )
    .unwrap();
    let newest = 1_795_250_000; // 2026-11-22
    for (i, msg) in DEMO.iter().enumerate() {
        let id = i as i64 + 1;
        let (addr, name) = msg.from;
        db.execute(
            "INSERT INTO addresses VALUES (?1, ?2, ?3)",
            params![id + 1, addr, name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO subjects VALUES (?1, ?2)",
            params![id, msg.subject],
        )
        .unwrap();
        db.execute(
            "INSERT INTO recipients (message, address, type) VALUES (?1, 1, 0)",
            [id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES (?1, ?1, ?2, ?3, ?4, '', ?1, NULL, ?5, ?6, 0, 0)",
            params![
                id,
                msg.conversation,
                msg.mailbox,
                id + 1,
                newest - id * 200_000,
                i % 3 != 0
            ],
        )
        .unwrap();
        if let Some(att) = msg.attachment {
            db.execute(
                "INSERT INTO attachments (message, attachment_id, name) VALUES (?1, '2', ?2)",
                params![id, att],
            )
            .unwrap();
        }
        let mut raw = format!(
            "From: {name} <{addr}>\r\nTo: me@home.example\r\nSubject: {}\r\n",
            msg.subject
        );
        match msg.attachment {
            None => {
                raw += &format!(
                    "Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
                    msg.body
                )
            }
            Some(att) => {
                let mime = if att.ends_with(".pdf") {
                    "application/pdf"
                } else {
                    "image/jpeg"
                };
                // ~48 KB of placeholder content, so sizes look realistic.
                let data =
                    "ZGVtbyBhdHRhY2htZW50IGNvbnRlbnQgZm9yIHNjcmVlbnNob3RzLg==\r\n".repeat(900);
                raw += &format!(
                    "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n\
                     Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n--b\r\n\
                     Content-Type: {mime}; name=\"{att}\"\r\n\
                     Content-Disposition: attachment; filename=\"{att}\"\r\n\
                     Content-Transfer-Encoding: base64\r\n\r\n{data}--b--\r\n",
                    msg.body
                );
            }
        }
        std::fs::write(
            msgs.join(format!("{id}.emlx")),
            format!("{}\n{raw}<plist/>", raw.len()),
        )
        .unwrap();
    }
}

fn id_of(subject: &str) -> i64 {
    DEMO.iter().position(|m| m.subject == subject).unwrap() as i64 + 1
}

fn render(name: &str, out: &Path, policy: &Path, setup: impl FnOnce(&mut App)) {
    let path = policy.to_path_buf();
    let mut h = Harness::builder()
        .with_size([1200.0, 800.0])
        .with_pixels_per_point(2.0)
        // Same system font fallback (symbols, emoji) as the real app.
        .with_context_setup(|ctx| {
            ctx.add_font_provider(Arc::new(
                egui_system_font_provider::SystemFontProvider::new(),
            ))
        })
        .allow_missing_glyphs()
        .build_eframe(move |_cc| App::new(path));
    setup(h.state_mut());
    // Let the background preview (and the detail / "as Claude" lookups) finish.
    for _ in 0..200 {
        h.step();
        let done = {
            let sh = h.state().shared.lock().unwrap();
            !sh.running && sh.report.is_some()
        };
        if done && h.state().detail_ready() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    h.run_steps(4);
    let img = h.render().expect("render");
    let file = out.join(format!("{name}.png"));
    img.save(&file).expect("save png");
    eprintln!("wrote {}", file.display());
}

#[test]
#[ignore = "writes screenshots (set MAILFILTER_UI_SHOTS)"]
fn shots() {
    let Ok(out) = std::env::var("MAILFILTER_UI_SHOTS") else {
        return;
    };
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();
    let demo = tempfile::tempdir().unwrap();
    build_demo_store(demo.path());
    // SAFETY: this test is the only one in this binary that touches the
    // environment, and it sets these before any preview thread starts.
    unsafe {
        std::env::set_var("MAILFILTER_MAIL_DIR", demo.path());
        std::env::set_var("MAILFILTER_INDEX", demo.path().join("index.sqlite"));
    }
    let policy = demo.path().join("policy.toml");
    std::fs::write(&policy, DEMO_POLICY).unwrap();
    let typos = demo.path().join("typos.toml");
    std::fs::write(
        &typos,
        format!(
            "{DEMO_POLICY}\n[[allow]]\nname = \"Typos\"\nfrom = [\"@acme.example\", \"bob @x.com\", \"*@friends.example\"]\nsubject_contains = [\"a\"]\n"
        ),
    )
    .unwrap();
    let empty = demo.path().join("empty.toml");
    std::fs::write(&empty, "[settings]\nstrip_quoted = true\n").unwrap();

    // README: editing a rule while checking why an email is hidden.
    render("editor", &out, &policy, |a| {
        a.selection = Selection::Allow(2);
        a.rule_filter = false;
        a.preview_tab = PreviewTab::All;
        a.selected_row = Some(id_of("Lunch?"));
    });
    // README: an email exactly as Claude receives it.
    render("as-claude", &out, &policy, |a| {
        a.selection = Selection::Allow(0);
        let id = id_of("Re: Water damage – works completed");
        a.selected_row = Some(id);
        a.claude_view = Some(ClaudeView::new(id, true));
    });
    render("settings", &out, &policy, |a| {
        a.selection = Selection::Settings
    });
    render("blocked", &out, &policy, |a| {
        a.selection = Selection::Settings;
        a.preview_tab = PreviewTab::Blocked;
        a.selected_row = Some(id_of("Payslip November"));
    });
    render("typos", &out, &typos, |a| a.selection = Selection::Allow(3));
    render("empty", &out, &empty, |a| a.selection = Selection::Settings);
}
