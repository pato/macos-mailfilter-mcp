//! Background filling of the text index.
//!
//! The warmer keeps its state across passes so that a pass costs work in
//! proportion to what changed in the Mail store:
//!
//! * If Mail's `Envelope Index` (and its WAL) has the same modification time
//!   as at the end of the last finished pass, the pass stops after two `stat`
//!   calls.
//! * Otherwise it walks the directory tree (directories only, never the
//!   contents of `Messages` or `Attachments`) and lists only the `Messages`
//!   folders whose modification time changed. Adding, removing or renaming a
//!   message file (e.g. `.partial.emlx` -> `.emlx`) changes it.
//! * A file rewritten in place doesn't change its folder's modification time,
//!   so every `FULL_SWEEP_EVERY` a changed pass checks every folder. Missing
//!   such a file in between is harmless: the index is keyed by file stamp, so
//!   queries notice the stale entry and parse the file themselves.
//! * Only one process warms at a time: a pass first takes an exclusive lock
//!   next to the text index and keeps it for the life of the process. Other
//!   copies skip their passes; they share the same index on disk.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;

use crate::index::{self, TextIndex};

const FULL_SWEEP_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Mail's index hasn't changed since the last finished pass.
    Unchanged,
    /// Another process holds the warm-up lock.
    Locked,
    /// The pass ran and parsed this many message files.
    Ran(usize),
}

/// Counters for tests and diagnostics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stats {
    /// `Messages` folders whose entries were listed.
    pub dir_listings: usize,
    /// Message files parsed and written to the index.
    pub files_parsed: usize,
    /// Loads of every stamp from the text index.
    pub stamp_loads: usize,
}

pub(crate) struct Warmer {
    root: PathBuf,
    index: TextIndex,
    lock_path: PathBuf,
    lock: Option<File>,
    /// Envelope Index stamp at the start of the last finished pass.
    db_stamp: Option<SystemTime>,
    /// `Messages` folder -> modification time when last listed.
    dirs: HashMap<PathBuf, SystemTime>,
    /// Message id -> stamp of what the index holds.
    known: Option<HashMap<i64, i64>>,
    last_full_sweep: Option<Instant>,
    full_sweep_every: Duration,
    pub stats: Stats,
}

impl Warmer {
    pub fn open(root: PathBuf, index_path: &Path) -> Result<Self> {
        Ok(Self {
            index: TextIndex::open(index_path)?,
            lock_path: index_path.with_extension("lock"),
            root,
            lock: None,
            db_stamp: None,
            dirs: HashMap::new(),
            known: None,
            last_full_sweep: None,
            full_sweep_every: FULL_SWEEP_EVERY,
            stats: Stats::default(),
        })
    }

    fn db_stamp(&self) -> Option<SystemTime> {
        let data = self.root.join("MailData");
        let m = |name: &str| {
            std::fs::metadata(data.join(name))
                .and_then(|m| m.modified())
                .ok()
        };
        m("Envelope Index").max(m("Envelope Index-wal"))
    }

    fn try_lock(&mut self) -> bool {
        if self.lock.is_some() {
            return true;
        }
        let Ok(f) = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&self.lock_path)
        else {
            return false;
        };
        if f.try_lock().is_err() {
            return false;
        }
        self.lock = Some(f);
        true
    }

    pub fn pass(&mut self) -> Outcome {
        let stamp = self.db_stamp();
        if stamp.is_some() && stamp == self.db_stamp {
            return Outcome::Unchanged;
        }
        if !self.try_lock() {
            return Outcome::Locked;
        }
        let full = self
            .last_full_sweep
            .is_none_or(|t| t.elapsed() >= self.full_sweep_every);
        if full {
            self.last_full_sweep = Some(Instant::now());
        }
        let parsed = self.scan(full);
        self.index.flush();
        // Recorded only now: a pass that stops early is retried next time.
        self.db_stamp = stamp;
        Outcome::Ran(parsed)
    }

    fn scan(&mut self, full: bool) -> usize {
        if self.known.is_none() {
            self.known = Some(self.index.stamps());
            self.stats.stamp_loads += 1;
        }
        let mut seen = HashMap::new();
        let mut parsed = 0;
        for dir in messages_dirs(&self.root) {
            // Take the folder's time *before* listing it: a file added during
            // the listing then shows up as a change next time.
            let Ok(mtime) = std::fs::metadata(&dir).and_then(|m| m.modified()) else {
                continue;
            };
            if full || self.dirs.get(&dir) != Some(&mtime) {
                parsed += self.index_dir(&dir);
            }
            seen.insert(dir, mtime);
        }
        self.dirs = seen;
        parsed
    }

    fn index_dir(&mut self, dir: &Path) -> usize {
        self.stats.dir_listings += 1;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let known = self.known.as_mut().expect("loaded in scan");
        let mut parsed = 0;
        for e in entries.filter_map(|e| e.ok()) {
            let path = e.path();
            let Some(id) = emlx_id(&path) else { continue };
            let Ok(meta) = e.metadata() else { continue };
            let stamp = index::stamp(&path, &meta);
            if known.get(&id) == Some(&stamp) {
                continue;
            }
            let text = crate::store::searchable_text(&path);
            self.index.put(id, stamp, text.as_deref());
            known.insert(id, stamp);
            parsed += 1;
        }
        self.stats.files_parsed += parsed;
        parsed
    }

    #[cfg(test)]
    fn with_full_sweep_every(mut self, d: Duration) -> Self {
        self.full_sweep_every = d;
        self
    }
}

/// Every `Messages` folder under `root`, found without listing the contents
/// of `Messages` or `Attachments` folders.
fn messages_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let walker = walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
        if !e.file_type().is_dir() {
            return false;
        }
        match e.file_name().to_str() {
            Some("Messages") => {
                found.push(e.path().to_path_buf());
                false
            }
            Some("Attachments") => false,
            _ => true,
        }
    });
    walker.for_each(drop);
    found
}

/// `123.emlx` / `123.partial.emlx` -> 123.
fn emlx_id(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".emlx")?;
    stem.strip_suffix(".partial").unwrap_or(stem).parse().ok()
}

/// Keep the text index filled in the background: index all mail once, then
/// pick up new or changed messages every `interval`. Indexing never affects
/// what is visible, only how fast text rules are.
pub fn spawn(interval: Duration) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut warmer: Option<Warmer> = None;
        loop {
            if warmer.is_none() {
                match crate::store::default_mail_root()
                    .and_then(|root| Warmer::open(root, &index::default_index_path()))
                {
                    Ok(w) => warmer = Some(w),
                    Err(e) => eprintln!("mailfilter: index warm-up skipped: {e:#}"),
                }
            }
            if let Some(w) = &mut warmer {
                let t = Instant::now();
                if let Outcome::Ran(n) = w.pass()
                    && n > 0
                {
                    eprintln!(
                        "mailfilter: indexed {n} messages in {:.1}s",
                        t.elapsed().as_secs_f64()
                    );
                }
            }
            std::thread::sleep(interval);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("MailData")).unwrap();
            std::fs::create_dir_all(dir.path().join("ACC/INBOX.mbox/X/Data/Messages")).unwrap();
            // An attachment folder holding a file named like a message: never listed.
            let att = dir.path().join("ACC/INBOX.mbox/X/Data/Attachments/1/2");
            std::fs::create_dir_all(&att).unwrap();
            std::fs::write(att.join("99.emlx"), "not a message").unwrap();
            let f = Self { dir };
            f.touch_db();
            f
        }
        fn root(&self) -> PathBuf {
            self.dir.path().to_path_buf()
        }
        fn index_path(&self) -> PathBuf {
            self.dir.path().join("index/text-index.sqlite")
        }
        fn warmer(&self) -> Warmer {
            Warmer::open(self.root(), &self.index_path()).unwrap()
        }
        fn msg_path(&self, name: &str) -> PathBuf {
            self.dir
                .path()
                .join("ACC/INBOX.mbox/X/Data/Messages")
                .join(name)
        }
        fn write_msg(&self, name: &str, body: &str) {
            let raw = format!("From: a@b.com\r\nSubject: s\r\n\r\n{body}\r\n");
            std::fs::write(
                self.msg_path(name),
                format!("{}\n{}<plist/>", raw.len(), raw),
            )
            .unwrap();
        }
        /// Mail writing its index: new modification time.
        fn touch_db(&self) {
            tick();
            std::fs::write(self.dir.path().join("MailData/Envelope Index"), b"db").unwrap();
        }
        /// The index's text for the file as it is now (`None` if missing or
        /// stale), checked to equal what parsing the file gives.
        fn indexed(&self, id: i64, path: &str) -> Option<String> {
            let p = self.msg_path(path);
            let stamp = index::stamp(&p, &std::fs::metadata(&p).unwrap());
            let hit = TextIndex::open(&self.index_path())
                .unwrap()
                .get(id, stamp)?;
            assert_eq!(hit, crate::store::searchable_text(&p));
            hit
        }
    }

    /// Let file modification times move on.
    fn tick() {
        std::thread::sleep(Duration::from_millis(20));
    }

    #[test]
    fn unchanged_store_costs_nothing_after_first_pass() {
        let f = Fixture::new();
        f.write_msg("1.emlx", "hello");
        f.write_msg("2.partial.emlx", "world");
        let mut w = f.warmer();
        assert_eq!(w.pass(), Outcome::Ran(2));
        let after_first = w.stats;
        assert_eq!(
            after_first.dir_listings, 1,
            "the Attachments folder is not listed"
        );
        for _ in 0..3 {
            assert_eq!(w.pass(), Outcome::Unchanged);
        }
        assert_eq!(w.stats, after_first);
        assert!(f.indexed(1, "1.emlx").is_some_and(|t| t.contains("hello")));
    }

    #[test]
    fn db_change_without_new_files_lists_nothing() {
        let f = Fixture::new();
        f.write_msg("1.emlx", "hello");
        let mut w = f.warmer();
        assert_eq!(w.pass(), Outcome::Ran(1));
        let before = w.stats;
        f.touch_db();
        assert_eq!(w.pass(), Outcome::Ran(0));
        assert_eq!(w.stats.dir_listings, before.dir_listings);
        assert_eq!(w.stats.stamp_loads, 1, "stamps are loaded once per process");
    }

    #[test]
    fn new_and_replaced_messages_are_picked_up() {
        let f = Fixture::new();
        f.write_msg("1.emlx", "hello");
        let mut w = f.warmer();
        assert_eq!(w.pass(), Outcome::Ran(1));

        tick();
        f.write_msg("2.emlx", "new mail");
        f.touch_db();
        assert_eq!(w.pass(), Outcome::Ran(1), "only the new file is parsed");
        assert!(
            f.indexed(2, "2.emlx")
                .is_some_and(|t| t.contains("new mail"))
        );

        // Mail finishing a download: the .partial file is replaced.
        tick();
        let raw = "From: a@b.com\r\nSubject: s\r\n\r\nfull body\r\n";
        let tmp = f.msg_path("tmp");
        std::fs::write(&tmp, format!("{}\n{}<plist/>", raw.len(), raw)).unwrap();
        std::fs::rename(&tmp, f.msg_path("1.emlx")).unwrap();
        f.touch_db();
        assert_eq!(w.pass(), Outcome::Ran(1));
        assert!(
            f.indexed(1, "1.emlx")
                .is_some_and(|t| t.contains("full body"))
        );
    }

    #[test]
    fn in_place_rewrite_is_caught_by_full_sweep() {
        let f = Fixture::new();
        f.write_msg("1.emlx", "hello");
        let mut w = f.warmer().with_full_sweep_every(Duration::ZERO);
        assert_eq!(w.pass(), Outcome::Ran(1));
        tick();
        f.write_msg("1.emlx", "rewritten"); // same folder mtime
        f.touch_db();
        assert_eq!(w.pass(), Outcome::Ran(1));
        assert!(
            f.indexed(1, "1.emlx")
                .is_some_and(|t| t.contains("rewritten"))
        );
    }

    #[test]
    fn only_one_copy_warms() {
        let f = Fixture::new();
        f.write_msg("1.emlx", "hello");
        let mut a = f.warmer();
        let mut b = f.warmer();
        assert_eq!(a.pass(), Outcome::Ran(1));
        assert_eq!(b.pass(), Outcome::Locked);
        assert_eq!(b.stats, Stats::default(), "the second copy did no work");
        f.touch_db();
        assert_eq!(b.pass(), Outcome::Locked);
        // When the first copy exits, the other one takes over.
        drop(a);
        assert_eq!(
            b.pass(),
            Outcome::Ran(0),
            "already indexed by the first copy"
        );
    }
}

/// Manual check against the real Mail store:
/// `MAILFILTER_WARM_INDEX=/path/to/copy.sqlite cargo test --release -p mailfilter-core real_store -- --ignored --nocapture`
#[cfg(test)]
#[test]
#[ignore]
fn real_store_passes() {
    let index =
        PathBuf::from(std::env::var_os("MAILFILTER_WARM_INDEX").expect("MAILFILTER_WARM_INDEX"));
    let mut w = Warmer::open(crate::store::default_mail_root().unwrap(), &index).unwrap();
    for i in 0..3 {
        let t = Instant::now();
        let o = w.pass();
        println!(
            "pass {i}: {o:?} in {:.3}s, {:?}",
            t.elapsed().as_secs_f64(),
            w.stats
        );
    }
    w.db_stamp = None; // as if Mail had written to its index
    let t = Instant::now();
    let o = w.pass();
    println!(
        "after db change: {o:?} in {:.3}s, {:?}",
        t.elapsed().as_secs_f64(),
        w.stats
    );
}
