//! Download history is stored in SQLite (one file: droven.db).
use rusqlite::{params, Connection};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicI32, Ordering::Relaxed},
        Mutex,
    },
    time::Duration,
};

/// One history row.
/// state: "Q" = queued, "P" = paused/unfinished, "F" = failed, "D" = done.
pub struct Record {
    pub id: i32,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub dest: String,
    pub name: String,
    pub total: u64,
    pub downloaded: u64,
    pub state: String,
    pub error: String,
    pub limit_kb: u64,
    pub added: String,
    pub resolved: bool,
    pub shutdown: bool,
}

pub struct Db {
    conn: Mutex<Connection>,
    fallback_id: AtomicI32,
}

impl Db {
    /// Open the database. If the file cannot be opened, use an in-memory database
    /// (the app keeps working, only history is not persisted).
    pub fn open(path: &Path) -> Self {
        let conn = Connection::open(path)
            .or_else(|_| Connection::open_in_memory())
            .expect("Could not open SQLite");

        // WAL + NORMAL keeps progress updates from fsync-ing on every write. With the
        // default rollback journal, a single UPDATE could block for seconds while a big
        // download saturates the disk, and the UI thread waits on this connection.
        let _ = conn.query_row::<String, _, _>("PRAGMA journal_mode=WAL", [], |r| r.get(0));
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let _ = conn.busy_timeout(Duration::from_secs(5));

        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS downloads (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                url        TEXT NOT NULL,
                headers    TEXT NOT NULL DEFAULT '[]',
                dest       TEXT NOT NULL DEFAULT '',
                name       TEXT NOT NULL DEFAULT '',
                total      INTEGER NOT NULL DEFAULT 0,
                downloaded INTEGER NOT NULL DEFAULT 0,
                state      TEXT NOT NULL DEFAULT 'P',
                error      TEXT NOT NULL DEFAULT '',
                limit_kb   INTEGER NOT NULL DEFAULT 0,
                added      TEXT NOT NULL DEFAULT '',
                resolved   INTEGER NOT NULL DEFAULT 0
            );",
        );
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN shutdown INTEGER NOT NULL DEFAULT 0", []);

        Self { conn: Mutex::new(conn), fallback_id: AtomicI32::new(-1) }
    }

    /// Add a new download and return its id.
    pub fn insert(&self, url: &str, headers: &[(String, String)], name: &str, state: &str, added: &str) -> i32 {
        let conn = self.conn.lock().unwrap();
        let headers = serde_json::to_string(headers).unwrap_or_else(|_| "[]".into());
        match conn.execute(
            "INSERT INTO downloads (url, headers, name, state, added) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![url, headers, name, state, added],
        ) {
            Ok(_) => conn.last_insert_rowid() as i32,
            Err(_) => self.fallback_id.fetch_sub(1, Relaxed), // negative id = not persisted
        }
    }

    /// The real file name and destination are already determined.
    pub fn set_resolved(&self, id: i32, dest: &str, name: &str, total: u64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE downloads SET dest = ?1, name = ?2, total = ?3, resolved = 1 WHERE id = ?4",
            params![dest, name, total as i64, id],
        );
    }

    pub fn set_state(&self, id: i32, state: &str, error: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE downloads SET state = ?1, error = ?2 WHERE id = ?3",
            params![state, error, id],
        );
    }

    pub fn set_progress(&self, id: i32, downloaded: u64, total: u64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE downloads SET downloaded = ?1, total = CASE WHEN ?2 > 0 THEN ?2 ELSE total END WHERE id = ?3",
            params![downloaded as i64, total as i64, id],
        );
    }

    /// Mark as done. Headers (including cookies) are cleared because they are no longer needed.
    pub fn mark_done(&self, id: i32) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE downloads SET state = 'D', error = '', headers = '[]', downloaded = total WHERE id = ?1",
            params![id],
        );
    }

    pub fn set_limit(&self, id: i32, kb: u64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE downloads SET limit_kb = ?1 WHERE id = ?2",
            params![kb as i64, id],
        );
    }

    pub fn set_shutdown(&self, id: i32, on: bool) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE downloads SET shutdown = ?1 WHERE id = ?2",
            params![on as i64, id],
        );
    }

    pub fn delete(&self, id: i32) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM downloads WHERE id = ?1", params![id]);
    }

    /// All history, ordered from oldest to newest.
    pub fn load_all(&self) -> Vec<Record> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, url, headers, dest, name, total, downloaded, state, error, limit_kb, added, resolved, shutdown
             FROM downloads ORDER BY id ASC",
        ) else {
            return vec![];
        };

        let rows = stmt.query_map([], |r| {
            let headers: String = r.get(2)?;
            Ok(Record {
                id: r.get::<_, i64>(0)? as i32,
                url: r.get(1)?,
                headers: serde_json::from_str(&headers).unwrap_or_default(),
                dest: r.get(3)?,
                name: r.get(4)?,
                total: r.get::<_, i64>(5)? as u64,
                downloaded: r.get::<_, i64>(6)? as u64,
                state: r.get(7)?,
                error: r.get(8)?,
                limit_kb: r.get::<_, i64>(9)? as u64,
                added: r.get(10)?,
                resolved: r.get::<_, i64>(11)? != 0,
                shutdown: r.get::<_, i64>(12)? != 0,
            })
        });

        let out: Vec<Record> = match rows {
            Ok(it) => it.filter_map(|x| x.ok()).collect(),
            Err(_) => vec![],
        };
        out
    }
}
