//! Headless screenshots of the editor (no window or display needed):
//!
//! MAILFILTER_UI_SHOTS=out_dir MAILFILTER_MAIL_DIR=... MAILFILTER_INDEX=... \
//!   cargo test -p mailfilter-ui --release shots -- --ignored
//!
//! Policies come from MAILFILTER_UI_SHOTS_POLICY (and `*-empty.toml`,
//! `*-typos.toml` next to it when present).

use std::path::{Path, PathBuf};
use std::time::Duration;

use egui_kittest::Harness;

use crate::preview_panel::{ClaudeView, PreviewTab};
use crate::{App, Selection};

fn render(name: &str, out: &Path, policy: &Path, setup: impl FnOnce(&mut App)) {
    let path = policy.to_path_buf();
    let mut h = Harness::builder()
        .with_size([1100.0, 760.0])
        .with_pixels_per_point(2.0)
        // The headless harness has no system font fallback (emoji): draw boxes.
        .allow_missing_glyphs()
        .build_eframe(move |_cc| App::new(path));
    setup(h.state_mut());
    // Let the background preview (and the detail / "as Claude" lookups) finish.
    for _ in 0..120 {
        h.step();
        let s = h.state();
        let done = {
            let sh = s.shared.lock().unwrap();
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
#[ignore = "writes screenshots; needs a mail store"]
fn shots() {
    let (Ok(out), Ok(policy)) = (
        std::env::var("MAILFILTER_UI_SHOTS"),
        std::env::var("MAILFILTER_UI_SHOTS_POLICY"),
    ) else {
        return;
    };
    let out = PathBuf::from(out);
    let policy = PathBuf::from(policy);
    let sibling = |suffix: &str| {
        policy.with_file_name(format!(
            "{}-{suffix}.toml",
            policy.file_stem().unwrap().to_string_lossy()
        ))
    };
    std::fs::create_dir_all(&out).unwrap();

    render("settings", &out, &policy, |a| {
        a.selection = Selection::Settings
    });
    render("rule", &out, &policy, |a| a.selection = Selection::Allow(2));
    render("hidden-detail", &out, &policy, |a| {
        a.selection = Selection::Settings;
        a.preview_tab = PreviewTab::Hidden;
        a.selected_row = Some(9);
    });
    render("as-claude", &out, &policy, |a| {
        a.selection = Selection::Allow(2);
        a.selected_row = Some(8);
        a.claude_view = Some(ClaudeView::new(8, true));
    });
    if sibling("typos").exists() {
        render("typos", &out, &sibling("typos"), |a| {
            a.selection = Selection::Allow(3)
        });
    }
    if sibling("empty").exists() {
        render("empty", &out, &sibling("empty"), |a| {
            a.selection = Selection::Settings
        });
    }
}
