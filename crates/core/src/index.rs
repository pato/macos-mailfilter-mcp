//! A persistent cache of each message's searchable text, so text rules don't
//! have to parse every `.emlx` file on every run.
//!
//! Each row is keyed by message id and a *stamp* derived from the message
//! file (its name and size). A hit returns exactly the lowercased text the
//! parser produced for that file, so matching through the cache is identical
//! to matching against the file; a changed file has a different stamp and is
//! parsed again.
//!
//! The cache holds mail text in plain form. It lives next to the policy, in a
//! folder Claude Code should be sandboxed out of (see README), and is created
//! with owner-only permissions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

const SCHEMA_VERSION: i64 = 1;
const COMMIT_EVERY: usize = 500;
const COMMIT_AFTER: Duration = Duration::from_secs(2);

pub(crate) struct TextIndex {
    conn: Connection,
    pending: usize,
    tx_started: Option<Instant>,
}

pub fn default_index_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MAILFILTER_INDEX") {
        return PathBuf::from(p);
    }
    crate::Policy::default_path().with_file_name("text-index.sqlite")
}

impl TextIndex {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        restrict_permissions(path);
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != SCHEMA_VERSION {
            conn.execute_batch(
                "DROP TABLE IF EXISTS texts;
                 CREATE TABLE texts (id INTEGER PRIMARY KEY, stamp INTEGER NOT NULL, text TEXT);",
            )?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        // Lets `stamps()` read (id, stamp) without touching the text pages.
        conn.execute_batch("CREATE INDEX IF NOT EXISTS texts_stamp ON texts(stamp);")?;
        Ok(Self {
            conn,
            pending: 0,
            tx_started: None,
        })
    }

    /// `Some(text)` on a hit (`text` is `None` when the file could not be
    /// parsed); `None` on a miss or a stale entry.
    #[cfg(test)]
    pub fn get(&self, id: i64, stamp: i64) -> Option<Option<String>> {
        self.conn
            .query_row("SELECT stamp, text FROM texts WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()
            .ok()
            .flatten()
            .filter(|(s, _)| *s == stamp)
            .map(|(_, t)| t)
    }

    /// Whether the indexed text of `id` contains `needle` (both lowercased):
    /// `Some(Some(bool))` on a hit, `Some(None)` if the file was unparseable,
    /// `None` on a miss or a stale entry.
    pub fn probe(&self, id: i64, stamp: i64, needle: &str) -> Option<Option<bool>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT text IS NULL, coalesce(instr(text, ?3) > 0, 0) FROM texts
                 WHERE id = ?1 AND stamp = ?2",
            )
            .ok()?;
        stmt.query_row(params![id, stamp, needle], |r| {
            Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?))
        })
        .optional()
        .ok()
        .flatten()
        .map(|(null, hit)| (!null).then_some(hit))
    }

    /// For every indexed message: `(id, stamp, contains needle?)`, with
    /// `None` for unparseable files. One sequential scan of the index.
    pub fn scan_contains(&mut self, needle: &str) -> Vec<(i64, i64, Option<bool>)> {
        self.flush();
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT id, stamp, text IS NULL, coalesce(instr(text, ?1) > 0, 0) FROM texts")
        else {
            return vec![];
        };
        stmt.query_map([needle], |r| {
            let null: bool = r.get(2)?;
            Ok((
                r.get(0)?,
                r.get(1)?,
                (!null).then_some(r.get::<_, bool>(3)?),
            ))
        })
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    /// Stamps of every indexed message (served by the `texts_stamp` index).
    pub fn stamps(&mut self) -> HashMap<i64, i64> {
        self.flush();
        let Ok(mut stmt) = self.conn.prepare("SELECT id, stamp FROM texts") else {
            return HashMap::new();
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }

    pub fn put(&mut self, id: i64, stamp: i64, text: Option<&str>) {
        if self.tx_started.is_none() && self.conn.execute_batch("BEGIN").is_ok() {
            self.tx_started = Some(Instant::now());
        }
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO texts (id, stamp, text) VALUES (?1, ?2, ?3)",
            params![id, stamp, text],
        );
        self.pending += 1;
        if self.pending >= COMMIT_EVERY
            || self.tx_started.is_some_and(|t| t.elapsed() > COMMIT_AFTER)
        {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        if self.tx_started.take().is_some() {
            let _ = self.conn.execute_batch("COMMIT");
        }
        self.pending = 0;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.conn
            .query_row("SELECT count(*) FROM texts", [], |r| r.get::<_, i64>(0))
            .map_or(0, |n| n as usize)
    }
}

impl Drop for TextIndex {
    fn drop(&mut self) {
        self.flush();
    }
}

fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for p in [
        path.to_path_buf(),
        path.with_extension("sqlite-wal"),
        path.with_extension("sqlite-shm"),
    ] {
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
}

/// Stamp of a message file, from its name, size and modification time. Any
/// change to the file (including Mail rewriting its flags) re-parses it.
pub(crate) fn stamp(path: &Path, meta: &std::fs::Metadata) -> i64 {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    // FNV-1a: stable across Rust versions, unlike `DefaultHasher`.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let name = path
        .file_name()
        .map(|n| n.as_encoded_bytes())
        .unwrap_or_default();
    for b in name
        .iter()
        .chain(&meta.len().to_le_bytes())
        .chain(&mtime.to_le_bytes())
    {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    }
    h as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_miss_and_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = TextIndex::open(&dir.path().join("i.sqlite")).unwrap();
        assert_eq!(idx.get(1, 10), None);
        idx.put(1, 10, Some("hello"));
        idx.put(2, 10, None);
        assert_eq!(idx.get(1, 10), Some(Some("hello".into())));
        assert_eq!(idx.get(2, 10), Some(None));
        assert_eq!(idx.get(1, 11), None, "stale stamp is a miss");
        idx.flush();
        drop(idx);
        let idx = TextIndex::open(&dir.path().join("i.sqlite")).unwrap();
        assert_eq!(idx.get(1, 10), Some(Some("hello".into())), "persisted");
        assert_eq!(idx.len(), 2);
    }
}
