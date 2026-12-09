//! The punch queue on disk: one SQLite row per punch, inserted when the
//! punch is acked and marked done (not rewritten with the rest) when the
//! server confirms it. The last 64 done rows are kept so a node's resend of
//! an old punch is still recognised; older ones are deleted.

use std::path::Path;

use loc_gateway_core::queue::{QueueStore, Saved, StoreError, StoredPunch};
use rusqlite::{params, Connection};

/// How many confirmed punches stay (their payloads feed `Saved::recent`).
const KEEP_DONE: i64 = 64;

pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS punches (
                seq INTEGER PRIMARY KEY,
                src INTEGER NOT NULL,
                rssi INTEGER,
                payload BLOB NOT NULL,
                done INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        Ok(Self { conn })
    }

    fn failed(e: rusqlite::Error) -> StoreError {
        StoreError::Failed(e.to_string())
    }
}

impl QueueStore for SqliteStore {
    fn load(&mut self) -> Saved {
        let read = || -> rusqlite::Result<Saved> {
            let mut stmt = self.conn.prepare("SELECT seq, src, rssi, payload, done FROM punches ORDER BY seq")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    StoredPunch {
                        seq: r.get::<_, i64>(0)? as u64,
                        src: r.get::<_, i64>(1)? as u16,
                        rssi: r.get::<_, Option<i64>>(2)?.map(|v| v as i16),
                        at_ms: 0,
                        payload: r.get(3)?,
                    },
                    r.get::<_, i64>(4)? != 0,
                ))
            })?;
            let mut saved = Saved { next_seq: 1, ..Default::default() };
            for row in rows {
                let (p, done) = row?;
                saved.next_seq = saved.next_seq.max(p.seq + 1);
                if done {
                    saved.recent.push(p.payload);
                } else {
                    saved.punches.push(p);
                }
            }
            let excess = saved.recent.len().saturating_sub(KEEP_DONE as usize);
            saved.recent.drain(..excess);
            Ok(saved)
        };
        read().unwrap_or_else(|e| {
            log::error!("punch queue unreadable, starting empty: {e}");
            Saved::default()
        })
    }

    fn append(&mut self, p: &StoredPunch) -> Result<(), StoreError> {
        self.conn
            .execute(
                "INSERT INTO punches (seq, src, rssi, payload, done) VALUES (?1, ?2, ?3, ?4, 0)",
                params![p.seq as i64, p.src as i64, p.rssi.map(|v| v as i64), p.payload],
            )
            .map(|_| ())
            .map_err(Self::failed)
    }

    fn confirm(&mut self, seqs: &[u64]) -> Result<(), StoreError> {
        let tx = self.conn.transaction().map_err(Self::failed)?;
        for seq in seqs {
            tx.execute("UPDATE punches SET done = 1 WHERE seq = ?1", [*seq as i64]).map_err(Self::failed)?;
        }
        tx.execute(
            "DELETE FROM punches WHERE done = 1 AND seq NOT IN (SELECT seq FROM punches WHERE done = 1 ORDER BY seq DESC LIMIT ?1)",
            [KEEP_DONE],
        )
        .map_err(Self::failed)?;
        tx.commit().map_err(Self::failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loc_gateway_core::queue::{Push, PunchQueue};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("loc-gw-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("queue.db")
    }

    #[test]
    fn sqlite_store_survives_restart() {
        let path = temp_db("restart");
        let mut q = PunchQueue::new(SqliteStore::open(&path).unwrap(), 10);
        assert_eq!(q.push(10, Some(-90), &[1, 2, 3], 0), Push::Queued(1));
        q.push(11, None, &[1, 2, 4], 0);
        q.confirm(&[1]);
        drop(q);
        let mut q = PunchQueue::new(SqliteStore::open(&path).unwrap(), 10);
        let p = q.pending(10, 0);
        assert_eq!((p.len(), p[0].seq, p[0].src), (1, 2, 11));
        assert_eq!(q.push(10, None, &[1, 2, 3], 0), Push::Duplicate, "a resend of a confirmed punch");
        assert_eq!(q.push(10, None, &[9, 9, 9], 0), Push::Queued(3));
    }

    #[test]
    fn a_punch_is_one_row_added_not_the_queue_rewritten() {
        let path = temp_db("rows");
        let mut s = SqliteStore::open(&path).unwrap();
        for seq in 1..=5u64 {
            s.append(&StoredPunch { seq, src: 10, rssi: None, at_ms: 0, payload: vec![seq as u8; 15] }).unwrap();
        }
        let count: i64 = s.conn.query_row("SELECT COUNT(*) FROM punches", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 5);
        assert_eq!(s.load().punches.len(), 5);
    }

    #[test]
    fn confirmed_rows_are_pruned_to_the_last_64_and_seqs_keep_counting() {
        let path = temp_db("prune");
        let mut s = SqliteStore::open(&path).unwrap();
        for seq in 1..=100u64 {
            s.append(&StoredPunch { seq, src: 10, rssi: Some(-80), at_ms: 0, payload: vec![seq as u8; 15] }).unwrap();
        }
        s.confirm(&(1..=100).collect::<Vec<_>>()).unwrap();
        let count: i64 = s.conn.query_row("SELECT COUNT(*) FROM punches", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 64);
        drop(s);
        let saved = SqliteStore::open(&path).unwrap().load();
        assert_eq!((saved.next_seq, saved.punches.len(), saved.recent.len()), (101, 0, 64));
        assert_eq!(saved.recent.last(), Some(&vec![100u8; 15]));
    }

    #[test]
    fn a_duplicate_seq_is_an_error_not_an_overwrite() {
        let path = temp_db("dup");
        let mut s = SqliteStore::open(&path).unwrap();
        let p = StoredPunch { seq: 1, src: 10, rssi: None, at_ms: 0, payload: vec![1; 15] };
        s.append(&p).unwrap();
        assert!(matches!(s.append(&p), Err(StoreError::Failed(_))));
    }
}
