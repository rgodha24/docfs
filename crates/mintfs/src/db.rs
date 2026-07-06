//! SQLite content cache.
//!
//! Layout follows the smfs approach: file bodies stored as 4096-byte chunks,
//! keyed by `(domain, deployment_id, path)`. Domain rows persist the pinned
//! site root and raw manifest so warmed domains survive daemon restarts.
//!
//! All access goes through a `Mutex<Connection>`; every operation is a
//! handful of indexed point queries, so holding the lock briefly from async
//! context is acceptable.

use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};

pub const CHUNK_SIZE: usize = 4096;
pub const DEFAULT_CACHE_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS domains (
    domain        TEXT PRIMARY KEY,
    site_root     TEXT NOT NULL,
    fs_prefix     TEXT NOT NULL,          -- '/'-joined components, '' for none
    deployment_id TEXT NOT NULL,
    manifest      TEXT NOT NULL,          -- raw llms.txt body
    resolved_at   INTEGER NOT NULL,
    last_access   INTEGER NOT NULL,
    last_check    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS files (
    domain        TEXT NOT NULL,
    deployment_id TEXT NOT NULL,
    path          TEXT NOT NULL,
    size          INTEGER NOT NULL,
    fetched_at    INTEGER NOT NULL,
    PRIMARY KEY (domain, deployment_id, path)
);
CREATE INDEX IF NOT EXISTS files_by_domain_path ON files (domain, path);

CREATE TABLE IF NOT EXISTS blobs (
    domain        TEXT NOT NULL,
    deployment_id TEXT NOT NULL,
    path          TEXT NOT NULL,
    chunk_no      INTEGER NOT NULL,
    data          BLOB NOT NULL,
    PRIMARY KEY (domain, deployment_id, path, chunk_no)
);
"#;

pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct DomainRow {
    pub domain: String,
    pub site_root: String,
    pub fs_prefix: String,
    pub deployment_id: String,
    pub manifest: String,
    pub resolved_at: i64,
    pub last_access: i64,
    pub last_check: i64,
}

#[derive(Debug)]
pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    // ── domains ────────────────────────────────────────────────────────────

    pub fn upsert_domain(&self, row: &DomainRow) -> Result<()> {
        self.conn.lock().execute(
            "INSERT INTO domains (domain, site_root, fs_prefix, deployment_id, manifest,
                                  resolved_at, last_access, last_check)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(domain) DO UPDATE SET
               site_root=?2, fs_prefix=?3, deployment_id=?4, manifest=?5,
               resolved_at=?6, last_access=?7, last_check=?8",
            params![
                row.domain,
                row.site_root,
                row.fs_prefix,
                row.deployment_id,
                row.manifest,
                row.resolved_at,
                row.last_access,
                row.last_check
            ],
        )?;
        Ok(())
    }

    pub fn load_domains(&self) -> Result<Vec<DomainRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT domain, site_root, fs_prefix, deployment_id, manifest,
                    resolved_at, last_access, last_check FROM domains",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(DomainRow {
                    domain: r.get(0)?,
                    site_root: r.get(1)?,
                    fs_prefix: r.get(2)?,
                    deployment_id: r.get(3)?,
                    manifest: r.get(4)?,
                    resolved_at: r.get(5)?,
                    last_access: r.get(6)?,
                    last_check: r.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_domain(&self, domain: &str) -> Result<Option<DomainRow>> {
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT domain, site_root, fs_prefix, deployment_id, manifest,
                        resolved_at, last_access, last_check
                 FROM domains WHERE domain = ?1",
                params![domain],
                |r| {
                    Ok(DomainRow {
                        domain: r.get(0)?,
                        site_root: r.get(1)?,
                        fs_prefix: r.get(2)?,
                        deployment_id: r.get(3)?,
                        manifest: r.get(4)?,
                        resolved_at: r.get(5)?,
                        last_access: r.get(6)?,
                        last_check: r.get(7)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn touch_access(&self, domain: &str, now: i64) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE domains SET last_access = ?2 WHERE domain = ?1",
            params![domain, now],
        )?;
        Ok(())
    }

    pub fn set_checked(&self, domain: &str, now: i64) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE domains SET last_check = ?2 WHERE domain = ?1",
            params![domain, now],
        )?;
        Ok(())
    }

    // ── files / blobs ──────────────────────────────────────────────────────

    /// Size of a cached file under the given deployment, if present.
    pub fn file_size(&self, domain: &str, dep: &str, path: &str) -> Result<Option<u64>> {
        let conn = self.conn.lock();
        let size = conn
            .query_row(
                "SELECT size FROM files WHERE domain=?1 AND deployment_id=?2 AND path=?3",
                params![domain, dep, path],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(size.map(|s| s as u64))
    }

    /// Newest cached size per path for a domain, regardless of deployment.
    /// Used to seed plausible sizes after a deployment change or warm start.
    pub fn file_sizes_latest(&self, domain: &str) -> Result<HashMap<String, (String, u64)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT path, deployment_id, size FROM files WHERE domain=?1
             ORDER BY fetched_at ASC",
        )?;
        let mut out = HashMap::new();
        let rows = stmt.query_map(params![domain], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (path, dep, size) = row?;
            out.insert(path, (dep, size as u64)); // later fetched_at wins
        }
        Ok(out)
    }

    /// Store a fetched file body: replaces any cached copy of this path in
    /// any deployment (this is where stale generations get dropped lazily).
    pub fn put_file(&self, domain: &str, dep: &str, path: &str, data: &[u8]) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM blobs WHERE domain=?1 AND path=?2",
            params![domain, path],
        )?;
        tx.execute(
            "DELETE FROM files WHERE domain=?1 AND path=?2",
            params![domain, path],
        )?;
        tx.execute(
            "INSERT INTO files (domain, deployment_id, path, size, fetched_at)
             VALUES (?1,?2,?3,?4,?5)",
            params![domain, dep, path, data.len() as i64, now_epoch()],
        )?;
        for (i, chunk) in data.chunks(CHUNK_SIZE).enumerate() {
            tx.execute(
                "INSERT INTO blobs (domain, deployment_id, path, chunk_no, data)
                 VALUES (?1,?2,?3,?4,?5)",
                params![domain, dep, path, i as i64, chunk],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Read `len` bytes at `offset` from a cached file. Prefers the given
    /// deployment; falls back to the newest cached generation of the path
    /// (serve-stale). Returns `None` when the path isn't cached at all.
    pub fn read_file(
        &self,
        domain: &str,
        dep: &str,
        path: &str,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>> {
        let conn = self.conn.lock();
        // Which deployment row do we actually have?
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT deployment_id, size FROM files
                 WHERE domain=?1 AND deployment_id=?2 AND path=?3",
                params![domain, dep, path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let row = match row {
            Some(r) => Some(r),
            None => conn
                .query_row(
                    "SELECT deployment_id, size FROM files
                     WHERE domain=?1 AND path=?2 ORDER BY fetched_at DESC LIMIT 1",
                    params![domain, path],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?,
        };
        let Some((use_dep, size)) = row else {
            return Ok(None);
        };
        let size = size as u64;
        if offset >= size || len == 0 {
            return Ok(Some(Vec::new()));
        }
        let end = (offset + len as u64).min(size);
        let first = (offset / CHUNK_SIZE as u64) as i64;
        let last = ((end - 1) / CHUNK_SIZE as u64) as i64;
        let mut stmt = conn.prepare(
            "SELECT chunk_no, data FROM blobs
             WHERE domain=?1 AND deployment_id=?2 AND path=?3
               AND chunk_no BETWEEN ?4 AND ?5 ORDER BY chunk_no",
        )?;
        let mut buf: Vec<u8> = Vec::with_capacity((end - offset) as usize);
        let rows = stmt.query_map(params![domain, use_dep, path, first, last], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        for row in rows {
            let (chunk_no, data) = row?;
            let chunk_start = chunk_no as u64 * CHUNK_SIZE as u64;
            let s = offset.saturating_sub(chunk_start).min(data.len() as u64) as usize;
            let e = (end - chunk_start).min(data.len() as u64) as usize;
            if s < e {
                buf.extend_from_slice(&data[s..e]);
            }
        }
        Ok(Some(buf))
    }

    // ── accounting / eviction ──────────────────────────────────────────────

    /// Total bytes of cached file content.
    pub fn total_cache_size(&self) -> Result<u64> {
        let conn = self.conn.lock();
        let total: i64 =
            conn.query_row("SELECT COALESCE(SUM(size),0) FROM files", [], |r| r.get(0))?;
        Ok(total as u64)
    }

    /// Per-domain cached content size.
    pub fn domain_sizes(&self) -> Result<Vec<(String, u64)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT domain, COALESCE(SUM(size),0) FROM files GROUP BY domain",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Drop all cached state for a domain (content + resolution row).
    pub fn evict_domain(&self, domain: &str) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM blobs WHERE domain=?1", params![domain])?;
        tx.execute("DELETE FROM files WHERE domain=?1", params![domain])?;
        tx.execute("DELETE FROM domains WHERE domain=?1", params![domain])?;
        tx.commit()?;
        Ok(())
    }

    /// LRU eviction by domain last-access: while total content size exceeds
    /// `cap`, drop the content (not the resolution row) of the
    /// least-recently-accessed domain, never touching `protect`.
    /// Returns the evicted domain names.
    pub fn evict_lru(&self, cap: u64, protect: &str) -> Result<Vec<String>> {
        let mut evicted = Vec::new();
        loop {
            if self.total_cache_size()? <= cap {
                break;
            }
            let victim: Option<String> = {
                let conn = self.conn.lock();
                conn.query_row(
                    "SELECT f.domain FROM files f
                     LEFT JOIN domains d ON d.domain = f.domain
                     WHERE f.domain != ?1
                     GROUP BY f.domain
                     ORDER BY COALESCE(MAX(d.last_access), 0) ASC LIMIT 1",
                    params![protect],
                    |r| r.get(0),
                )
                .optional()?
            };
            let Some(victim) = victim else { break };
            {
                let mut conn = self.conn.lock();
                let tx = conn.transaction()?;
                tx.execute("DELETE FROM blobs WHERE domain=?1", params![victim])?;
                tx.execute("DELETE FROM files WHERE domain=?1", params![victim])?;
                tx.commit()?;
            }
            tracing::info!(domain = %victim, "evicted domain content (LRU)");
            evicted.push(victim);
        }
        Ok(evicted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(domain: &str, access: i64) -> DomainRow {
        DomainRow {
            domain: domain.into(),
            site_root: format!("https://{domain}"),
            fs_prefix: String::new(),
            deployment_id: "d1".into(),
            manifest: "# T\n".into(),
            resolved_at: 1,
            last_access: access,
            last_check: 0,
        }
    }

    #[test]
    fn chunked_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        db.put_file("x.com", "d1", "a/b.md", &data).unwrap();
        assert_eq!(db.file_size("x.com", "d1", "a/b.md").unwrap(), Some(10_000));
        // whole file
        let all = db.read_file("x.com", "d1", "a/b.md", 0, 20_000).unwrap().unwrap();
        assert_eq!(all, data);
        // interior range crossing chunk boundaries
        let mid = db.read_file("x.com", "d1", "a/b.md", 4090, 20).unwrap().unwrap();
        assert_eq!(mid, &data[4090..4110]);
        // past EOF
        let past = db.read_file("x.com", "d1", "a/b.md", 99_999, 10).unwrap().unwrap();
        assert!(past.is_empty());
        // unknown path
        assert!(db.read_file("x.com", "d1", "nope.md", 0, 10).unwrap().is_none());
    }

    #[test]
    fn stale_fallback_and_replacement() {
        let db = Db::open_in_memory().unwrap();
        db.put_file("x.com", "old", "p.md", b"old content").unwrap();
        // Reading under a new deployment falls back to the stale copy.
        let stale = db.read_file("x.com", "new", "p.md", 0, 100).unwrap().unwrap();
        assert_eq!(stale, b"old content");
        // Writing the new generation replaces the old rows.
        db.put_file("x.com", "new", "p.md", b"new content").unwrap();
        assert_eq!(db.file_size("x.com", "old", "p.md").unwrap(), None);
        let fresh = db.read_file("x.com", "new", "p.md", 0, 100).unwrap().unwrap();
        assert_eq!(fresh, b"new content");
    }

    #[test]
    fn lru_eviction_respects_protect_and_order() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_domain(&row("a.com", 10)).unwrap();
        db.upsert_domain(&row("b.com", 20)).unwrap();
        db.upsert_domain(&row("c.com", 30)).unwrap();
        db.put_file("a.com", "d1", "x.md", &[1u8; 1000]).unwrap();
        db.put_file("b.com", "d1", "x.md", &[1u8; 1000]).unwrap();
        db.put_file("c.com", "d1", "x.md", &[1u8; 1000]).unwrap();
        // cap forces evicting until <= 1000 bytes; oldest (a.com) goes first,
        // c.com is protected.
        let evicted = db.evict_lru(1000, "c.com").unwrap();
        assert_eq!(evicted, vec!["a.com".to_string(), "b.com".to_string()]);
        assert_eq!(db.total_cache_size().unwrap(), 1000);
        // domain rows survive content eviction
        assert!(db.get_domain("a.com").unwrap().is_some());
    }

    #[test]
    fn domain_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_domain(&row("a.com", 10)).unwrap();
        let loaded = db.load_domains().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].domain, "a.com");
        db.touch_access("a.com", 99).unwrap();
        assert_eq!(db.get_domain("a.com").unwrap().unwrap().last_access, 99);
        db.evict_domain("a.com").unwrap();
        assert!(db.get_domain("a.com").unwrap().is_none());
    }
}
