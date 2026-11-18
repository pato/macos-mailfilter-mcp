//! Dev-only: `MAILFILTER_UI_SHOT=out.bmp` makes the app capture its own window
//! after a short delay, write it as a BMP and exit. Used for UI review without
//! needing macOS Screen Recording permission.

use std::time::{Duration, Instant};

use eframe::egui;

pub struct DevShot {
    out: String,
    start: Instant,
    requested: bool,
}

impl DevShot {
    pub fn from_env() -> Option<Self> {
        Some(Self {
            out: std::env::var("MAILFILTER_UI_SHOT").ok()?,
            start: Instant::now(),
            requested: false,
        })
    }

    pub fn tick(&mut self, ctx: &egui::Context) {
        if self.requested {
            return;
        }
        let delay = Duration::from_millis(
            std::env::var("MAILFILTER_UI_SHOT_DELAY_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2500),
        );
        if self.start.elapsed() < delay {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        self.requested = true;
        let out = self.out.clone();
        ctx.request_screenshot(move |img| {
            write_bmp(&out, img.size[0], img.size[1], &img.pixels).expect("write screenshot");
            std::process::exit(0);
        });
        ctx.request_repaint();
    }
}

fn write_bmp(path: &str, w: usize, h: usize, px: &[egui::Color32]) -> std::io::Result<()> {
    let row = w * 4;
    let size = 54 + row * h;
    let mut b = Vec::with_capacity(size);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(size as u32).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&54u32.to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(w as i32).to_le_bytes());
    b.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(&[0; 24]);
    for p in px {
        b.extend_from_slice(&[p.b(), p.g(), p.r(), 255]);
    }
    std::fs::write(path, b)
}
