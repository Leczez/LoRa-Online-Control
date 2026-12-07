// roc-server/src/store.rs
//
// Persisted log of punches received from one or more lora-server daemons.
// This is a separate store from lora-server's own punch_buffer — that one tracks
// "has this been pushed to us yet", this one tracks "has MIP/ROC clients
// already seen this" (its own incrementing id space, its own file).

use anyhow::Result;
use rusqlite::Connection;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq)]
pub struct StoredPunch {
    pub id: i64,
    pub card_id: u32,
    pub station: u8,
    pub time_s: u32,
}

/// One competition ID with punches, as listed on the dashboards.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CompetitionSummary {
    pub competition_id: String,
    pub punches: u64,
    /// ISO-8601 UTC, e.g. "2026-12-08T18:40:12Z".
    pub first_received: String,
    pub last_received: String,
}

/// One stored punch as shown on the dashboards.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentPunch {
    pub id: i64,
    pub card_id: u32,
    pub station: u8,
    pub time_s: u32,
    pub source: String,
    pub received_at_unix: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS punches (
                id       INTEGER PRIMARY KEY AUTOINCREMENT,
                card_id  INTEGER NOT NULL,
                station  INTEGER NOT NULL,
                time_s   INTEGER NOT NULL,
                source   TEXT NOT NULL,
                received_at TEXT NOT NULL DEFAULT (datetime('now')),
                competition_id TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        // Migration for a punches table that already existed before
        // competition_id was added — the CREATE TABLE above already
        // includes the column for a brand-new DB, so this is a no-op
        // there. SQLite has no "ADD COLUMN IF NOT EXISTS", so check first.
        // Existing rows backfill to '' (empty string), which can never
        // match a real (mandatory, non-empty) competition_id — exactly the
        // point: a previous competition's already-stored punches are
        // naturally excluded from every future one without needing to
        // manually wipe the database. See Args::competition_id's doc
        // comment in main.rs for the full rationale.
        let has_competition_id: bool = {
            let mut stmt = conn.prepare("SELECT 1 FROM pragma_table_info('punches') WHERE name = 'competition_id'")?;
            stmt.exists([])?
        };
        if !has_competition_id {
            conn.execute("ALTER TABLE punches ADD COLUMN competition_id TEXT NOT NULL DEFAULT ''", [])?;
        }
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn record(&self, card_id: u32, station: u8, time_s: u32, source: &str, competition_id: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO punches (card_id, station, time_s, source, competition_id) VALUES (?1, ?2, ?3, ?4, ?5)",
            (card_id, station, time_s, source, competition_id),
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// All punches with id strictly greater than `last_id` *and* tagged
    /// with `competition_id`, oldest first. The competition_id filter is
    /// what actually stops a previous event's punches (or a legacy,
    /// pre-migration row backfilled to `""`) from ever being served to a
    /// different one — a `last_id` cursor alone can't do this, since a
    /// fresh MEOS Online Input setup naturally starts from `lastId=0` and
    /// would otherwise receive every punch this server has ever stored,
    /// from any event. See Args::competition_id's doc comment in main.rs.
    pub fn since(&self, last_id: i64, competition_id: &str) -> Result<Vec<StoredPunch>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, card_id, station, time_s FROM punches WHERE id > ?1 AND competition_id = ?2 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![last_id, competition_id], |row| {
            Ok(StoredPunch {
                id: row.get(0)?,
                card_id: row.get(1)?,
                station: row.get(2)?,
                time_s: row.get(3)?,
            })
        })?;
        Ok(rows
            .filter_map(|r| r.inspect_err(|e| log::error!("corrupt punch row skipped: {e}")).ok())
            .collect())
    }

    /// A saved setting (the competition ID), or None if never saved.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
        let mut rows = stmt.query([key])?;
        Ok(match rows.next()? {
            Some(row) => Some(row.get(0)?),
            None => None,
        })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (key, value),
        )?;
        Ok(())
    }

    /// Newest punch id stored for `competition_id`, if any.
    pub fn latest_id(&self, competition_id: &str) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT MAX(id) FROM punches WHERE competition_id = ?1", [competition_id], |r| r.get(0))
            .map_err(Into::into)
    }

    /// Punches of `competition_id` with id > `after_id` (not yet fetched by
    /// MeOS): how many, and when the oldest arrived (unix seconds).
    pub fn unfetched(&self, competition_id: &str, after_id: i64) -> Result<(usize, Option<i64>)> {
        let conn = self.conn.lock().unwrap();
        let (n, oldest): (i64, Option<i64>) = conn.query_row(
            "SELECT COUNT(*), MIN(CAST(strftime('%s', received_at) AS INTEGER))
             FROM punches WHERE competition_id = ?1 AND id > ?2",
            rusqlite::params![competition_id, after_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((n as usize, oldest))
    }

    /// The newest `limit` punches of `competition_id`, newest first.
    pub fn recent(&self, competition_id: &str, limit: usize) -> Result<Vec<RecentPunch>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, card_id, station, time_s, source, CAST(strftime('%s', received_at) AS INTEGER)
             FROM punches WHERE competition_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![competition_id, limit as i64], |row| {
            Ok(RecentPunch {
                id: row.get(0)?,
                card_id: row.get(1)?,
                station: row.get(2)?,
                time_s: row.get(3)?,
                source: row.get(4)?,
                received_at_unix: row.get(5)?,
            })
        })?;
        Ok(rows
            .filter_map(|r| r.inspect_err(|e| log::error!("corrupt punch row skipped: {e}")).ok())
            .collect())
    }

    /// Today's date (`YYYY-MM-DD`, server-local per SQLite's own `date('now')`)
    /// for prefixing the ROC format's timestamp column — see
    /// roc.rs::render_roc_text for why only the date, not a per-punch
    /// lookup: the actual time-of-day in that column has to come from each
    /// punch's own `time_s` (the real SI punch time), not from anything
    /// stored per-row here. One query per response, not per punch, since
    /// the date is the same for the whole batch.
    /// Every competition ID that has punches (not the legacy empty one),
    /// newest activity first.
    pub fn competitions(&self) -> Result<Vec<CompetitionSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT competition_id, COUNT(*),
                    strftime('%Y-%m-%dT%H:%M:%SZ', MIN(received_at)),
                    strftime('%Y-%m-%dT%H:%M:%SZ', MAX(received_at))
             FROM punches WHERE competition_id != ''
             GROUP BY competition_id ORDER BY MAX(id) DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CompetitionSummary {
                competition_id: r.get(0)?,
                punches: r.get::<_, i64>(1)? as u64,
                first_received: r.get(2)?,
                last_received: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Deletes one competition's punches; returns how many. Punch IDs are
    /// AUTOINCREMENT, so later punches still get higher IDs than any deleted
    /// one (MeOS polls "after id N").
    pub fn clear_competition(&self, competition_id: &str) -> Result<usize> {
        Ok(self.conn.lock().unwrap().execute("DELETE FROM punches WHERE competition_id = ?1", [competition_id])?)
    }

    pub fn today(&self) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT date('now')", [], |row| row.get(0)).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competitions_lists_ids_with_counts_newest_first() {
        let store = Store::open(":memory:").unwrap();
        store.record(1, 31, 100, "lora", "old-event").unwrap();
        store.record(2, 31, 101, "lora", "old-event").unwrap();
        store.record(3, 32, 102, "test", "today").unwrap();
        store.conn.lock().unwrap().execute("INSERT INTO punches (card_id, station, time_s, source) VALUES (9, 9, 9, 'legacy')", []).unwrap();
        let list = store.competitions().unwrap();
        let ids: Vec<(&str, u64)> = list.iter().map(|c| (c.competition_id.as_str(), c.punches)).collect();
        assert_eq!(ids, vec![("today", 1), ("old-event", 2)]);
        assert!(list[0].first_received.ends_with('Z') && list[0].first_received.contains('T'), "{}", list[0].first_received);
    }

    #[test]
    fn clear_competition_deletes_only_that_id() {
        let store = Store::open(":memory:").unwrap();
        store.record(1, 31, 100, "lora", "a").unwrap();
        store.record(2, 31, 101, "lora", "a").unwrap();
        store.record(3, 31, 102, "lora", "b").unwrap();
        assert_eq!(store.clear_competition("a").unwrap(), 2);
        assert_eq!(store.clear_competition("a").unwrap(), 0);
        assert_eq!(store.since(0, "b").unwrap().len(), 1);
    }

    #[test]
    fn ids_keep_growing_after_clear() {
        let store = Store::open(":memory:").unwrap();
        store.record(1, 31, 100, "lora", "a").unwrap();
        let last = store.record(2, 31, 101, "lora", "a").unwrap();
        store.clear_competition("a").unwrap();
        let next = store.record(3, 31, 102, "lora", "a").unwrap();
        assert!(next > last, "MeOS polls 'after id {last}', so {next} must be higher");
    }

    #[test]
    fn test_settings_roundtrip() {
        let store = Store::open(":memory:").unwrap();
        assert_eq!(store.get_setting("competition_id").unwrap(), None);
        store.set_setting("competition_id", "10").unwrap();
        store.set_setting("competition_id", "11").unwrap();
        assert_eq!(store.get_setting("competition_id").unwrap().as_deref(), Some("11"));
    }

    #[test]
    fn test_unfetched_counts_after_id_and_scopes_competition() {
        let store = Store::open(":memory:").unwrap();
        let a = store.record(1, 31, 100, "10", "evt").unwrap();
        store.record(2, 32, 200, "10", "evt").unwrap();
        store.record(3, 33, 300, "10", "other").unwrap();
        let (n, oldest) = store.unfetched("evt", a).unwrap();
        assert_eq!(n, 1);
        assert!(oldest.is_some());
        assert_eq!(store.unfetched("evt", 0).unwrap().0, 2);
        assert_eq!(store.unfetched("nope", 0).unwrap(), (0, None));
        assert_eq!(store.latest_id("evt").unwrap(), Some(a + 1));
        assert_eq!(store.latest_id("nope").unwrap(), None);
    }

    #[test]
    fn test_recent_newest_first_limited() {
        let store = Store::open(":memory:").unwrap();
        for i in 0..5 {
            store.record(i, 31, 100 + i, "10", "evt").unwrap();
        }
        store.record(99, 31, 100, "10", "other").unwrap();
        let recent = store.recent("evt", 3).unwrap();
        assert_eq!(recent.iter().map(|p| p.card_id).collect::<Vec<_>>(), vec![4, 3, 2]);
        assert_eq!(recent[0].source, "10");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!((recent[0].received_at_unix - now).abs() < 60);
    }

    #[test]
    fn test_record_and_since() {
        let store = Store::open(":memory:").unwrap();
        store.record(111, 33, 36070, "local", "evt-1").unwrap();
        store.record(222, 50, 37300, "192.168.1.5", "evt-1").unwrap();

        let all = store.since(0, "evt-1").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].card_id, 111);
        assert_eq!(all[1].card_id, 222);
    }

    /// The actual point of this whole column: a punch recorded under one
    /// competition_id must never show up when querying a different one,
    /// regardless of lastId — this is what stops a previous event's data
    /// from leaking into a new one that reuses the same server/database.
    #[test]
    fn test_since_only_returns_matching_competition_id() {
        let store = Store::open(":memory:").unwrap();
        store.record(111, 33, 36070, "local", "evt-2024").unwrap();
        store.record(222, 50, 37300, "local", "evt-2025").unwrap();

        let evt_2024 = store.since(0, "evt-2024").unwrap();
        assert_eq!(evt_2024.len(), 1);
        assert_eq!(evt_2024[0].card_id, 111);

        let evt_2025 = store.since(0, "evt-2025").unwrap();
        assert_eq!(evt_2025.len(), 1);
        assert_eq!(evt_2025[0].card_id, 222);
    }

    /// A row inserted before the competition_id column existed (simulated
    /// here directly, since Store::open's migration backfills exactly this
    /// way on a pre-existing database) must never match a real competition
    /// id — it can't leak into any future event just because that event
    /// forgot to also filter it out some other way.
    #[test]
    fn test_since_excludes_legacy_rows_with_empty_competition_id() {
        let store = Store::open(":memory:").unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO punches (card_id, station, time_s, source) VALUES (?1, ?2, ?3, ?4)",
                (999, 1, 100, "local"),
            )
            .unwrap();
        }
        store.record(1, 1, 200, "local", "evt-2025").unwrap();

        let card_ids: Vec<u32> = store.since(0, "evt-2025").unwrap().iter().map(|p| p.card_id).collect();
        assert_eq!(card_ids, vec![1], "legacy row (empty competition_id) leaked into a real competition's results");
    }

    /// A row that can't deserialize (here: a station value that overflows
    /// u8, inserted via raw SQL to bypass record()'s type-safe API) must be
    /// skipped, not panic the whole since() call — surrounding valid rows
    /// still come back. This is what feeds MEOS via /mip and /roc, so a
    /// corrupt row silently taking the rest of the batch down with it would
    /// mean every later punch in that poll also vanishes from MEOS's view.
    #[test]
    fn test_since_skips_corrupt_row_without_losing_other_rows() {
        let store = Store::open(":memory:").unwrap();
        store.record(1, 1, 100, "local", "evt-1").unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO punches (card_id, station, time_s, source, competition_id) VALUES (?1, ?2, ?3, ?4, ?5)",
                (2, 99_999_i64, 200, "local", "evt-1"),
            )
            .unwrap();
        }
        store.record(3, 3, 300, "local", "evt-1").unwrap();

        let card_ids: Vec<u32> = store.since(0, "evt-1").unwrap().iter().map(|p| p.card_id).collect();
        assert_eq!(card_ids, vec![1, 3]);
    }

    #[test]
    fn test_since_only_returns_newer() {
        let store = Store::open(":memory:").unwrap();
        let id1 = store.record(1, 1, 100, "local", "evt-1").unwrap();
        store.record(2, 1, 200, "local", "evt-1").unwrap();

        let newer = store.since(id1, "evt-1").unwrap();
        assert_eq!(newer.len(), 1);
        assert_eq!(newer[0].card_id, 2);
    }
}
