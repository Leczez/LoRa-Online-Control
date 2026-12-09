//! The punch queue on disk: one SQLite row holding the queue's saved state,
//! written in a transaction on every change.

use std::path::Path;

use loc_gateway_core::queue::{QueueStore, Saved};
use rusqlite::Connection;

pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path)?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS queue (id INTEGER PRIMARY KEY CHECK (id = 1), saved TEXT NOT NULL);")?;
        Ok(Self { conn })
    }
}

impl QueueStore for SqliteStore {
    fn load(&mut self) -> Saved {
        let json: Option<String> = self.conn.query_row("SELECT saved FROM queue WHERE id = 1", [], |r| r.get(0)).ok();
        match json.map(|j| serde_json::from_str(&j)) {
            Some(Ok(saved)) => saved,
            Some(Err(e)) => {
                log::error!("punch queue unreadable, starting empty: {e}");
                Saved::default()
            }
            None => Saved::default(),
        }
    }

    fn save(&mut self, saved: &Saved) -> Result<(), String> {
        let json = serde_json::to_string(saved).map_err(|e| e.to_string())?;
        self.conn
            .execute("INSERT OR REPLACE INTO queue (id, saved) VALUES (1, ?1)", [json])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loc_gateway_core::queue::{Push, PunchQueue};

    #[test]
    fn sqlite_store_survives_restart() {
        let dir = std::env::temp_dir().join(format!("loc-gw-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("queue.db");
        let mut q = PunchQueue::new(SqliteStore::open(&path).unwrap(), 10);
        assert_eq!(q.push(10, Some(-90), &[1, 2, 3], 0), Push::Queued(1));
        q.push(11, None, &[1, 2, 4], 0);
        q.confirm(&[1]);
        drop(q);
        let q = PunchQueue::new(SqliteStore::open(&path).unwrap(), 10);
        let p = q.pending(10, 0);
        assert_eq!((p.len(), p[0].seq), (1, 2));
    }
}
