//! First start of 0.5.0 on a 0.4.x base station: carries roc-server's stored
//! punches and lora-server's not-yet-pushed punches and settings into the
//! one database. See the design, §5
//! (docs/superpowers/specs/2026-12-09-merge-into-lora-online-control-design.md).

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

/// What the import carried over (logged at start-up).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// roc-server punches copied with their ids (MeOS fetches by id).
    pub roc_punches: usize,
    /// lora-server punches roc-server never got, added as new rows.
    pub lora_unpushed: usize,
    /// The competition the unpushed punches went under.
    pub competition_id: String,
    /// lora-server's saved competition ID when it differed (usually why
    /// punches were stuck).
    pub lora_competition_id: Option<String>,
}

/// lora-server's operator settings carried over (roc-server only had the
/// competition ID).
const LORA_SETTINGS: [&str; 3] = ["expected_nodes", "test_card_id", "base_tx_power_dbm"];

fn open_old(path: &Path) -> Result<Option<Connection>> {
    if !path.exists() {
        return Ok(None);
    }
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", path.display()))?;
    Ok(Some(c))
}

fn setting(c: &Connection, key: &str) -> Result<Option<String>> {
    let mut stmt = c.prepare("SELECT value FROM settings WHERE key = ?1")?;
    let mut rows = stmt.query([key])?;
    Ok(match rows.next()? {
        Some(r) => Some(r.get::<_, String>(0)?).filter(|v| !v.trim().is_empty()),
        None => None,
    })
}

/// When `new_db` doesn't exist yet and one of the old databases does,
/// builds `new_db` from them: roc-server's punches with their ids, then
/// lora-server's unpushed punches under roc-server's competition ID (or
/// lora-server's, or `configured_competition_id`), then the settings. Old
/// files are only read. Built as `<new_db>.importing` and renamed at the
/// end, so a failure leaves no `new_db` behind (and the program refuses to
/// start). `Ok(None)` = nothing to do.
pub fn import_legacy(
    new_db: &Path, roc_db: Option<&Path>, lora_db: Option<&Path>, configured_competition_id: &str,
) -> Result<Option<ImportReport>> {
    if new_db.exists() {
        return Ok(None);
    }
    let exists = |p: Option<&Path>| p.is_some_and(|p| p.exists());
    // A missing mount would otherwise start an empty database silently, and
    // the import never runs again once it exists.
    for p in [roc_db, lora_db].into_iter().flatten().filter(|p| !p.exists()) {
        log::warn!("no 0.4.x database at {} to import", p.display());
    }
    if !exists(roc_db) && !exists(lora_db) {
        return Ok(None);
    }
    if let Some(parent) = new_db.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let tmp = new_db.with_file_name(format!(
        "{}.importing",
        new_db.file_name().and_then(|n| n.to_str()).unwrap_or("loc.db")
    ));
    let _ = std::fs::remove_file(&tmp);
    let result = build(&tmp, roc_db, lora_db, configured_competition_id);
    match result {
        Ok(report) => {
            std::fs::rename(&tmp, new_db).with_context(|| format!("renaming {} to {}", tmp.display(), new_db.display()))?;
            Ok(Some(report))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn build(tmp: &Path, roc_db: Option<&Path>, lora_db: Option<&Path>, configured: &str) -> Result<ImportReport> {
    // The new schema, exactly as the program creates it.
    drop(crate::meos::store::Store::open(tmp.to_str().context("database path isn't UTF-8")?)?);
    let mut new = Connection::open(tmp)?;
    let tx = new.transaction()?;
    let roc = match roc_db { Some(p) => open_old(p)?, None => None };
    let lora = match lora_db { Some(p) => open_old(p)?, None => None };

    let roc_id = match &roc { Some(c) => setting(c, "competition_id").context("reading roc-server's settings")?, None => None };
    let lora_id = match &lora { Some(c) => setting(c, "competition_id").context("reading lora-server's settings")?, None => None };
    // What MeOS used: roc-server's saved ID, else its env value — which the
    // settings migration made `configured`. Without a roc-server database,
    // lora-server's saved ID is the newest.
    let saved = if roc.is_some() { roc_id.clone() } else { lora_id.clone() };
    let competition_id = saved.clone().unwrap_or_else(|| configured.to_string());

    let mut roc_punches = 0;
    if let Some(c) = &roc {
        // AUTOINCREMENT's high-water mark: ids of cleared punches are never
        // handed out again (MeOS may have fetched past them).
        let roc_seq: i64 = c
            .query_row("SELECT seq FROM sqlite_sequence WHERE name = 'punches'", [], |r| r.get(0))
            .unwrap_or(0);
        let mut stmt = c
            .prepare("SELECT id, card_id, station, time_s, source, received_at, competition_id FROM punches ORDER BY id")
            .context("reading roc-server's punches")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            tx.execute(
                "INSERT INTO punches (id, card_id, station, time_s, source, received_at, competition_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?
                ],
            )?;
            roc_punches += 1;
        }
        tx.execute(
            "UPDATE sqlite_sequence SET seq = MAX(seq, ?1) WHERE name = 'punches'",
            [roc_seq],
        )?;
        tx.execute(
            "INSERT INTO sqlite_sequence (name, seq) SELECT 'punches', ?1 WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'punches')",
            [roc_seq],
        )?;
    }

    let mut lora_unpushed = 0;
    if let Some(c) = &lora {
        let mut stmt = c
            .prepare("SELECT card_id, station, time_s, source, created_at FROM punches WHERE sent = 0 ORDER BY id")
            .context("reading lora-server's punch buffer")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let created: i64 = r.get(4)?;
            tx.execute(
                "INSERT INTO punches (card_id, station, time_s, source, received_at, competition_id)
                 VALUES (?1, ?2, ?3, ?4, CASE WHEN ?5 > 0 THEN datetime(?5, 'unixepoch') ELSE datetime('now') END, ?6)",
                rusqlite::params![r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, created, competition_id],
            )?;
            lora_unpushed += 1;
        }
        for key in LORA_SETTINGS {
            if let Some(v) = setting(c, key)? {
                tx.execute("INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)", [key, v.as_str()])?;
            }
        }
    }
    if saved.is_some() {
        tx.execute("INSERT OR REPLACE INTO settings (key, value) VALUES ('competition_id', ?1)", [&competition_id])?;
    }
    tx.commit()?;
    drop(new);
    Ok(ImportReport {
        roc_punches,
        lora_unpushed,
        lora_competition_id: lora_id.filter(|l| roc.is_some() && *l != competition_id),
        competition_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meos::store::Store;
    use std::path::PathBuf;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("loc-import-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A 0.4.x roc-server database: punches with the given ids.
    fn roc_db(path: &Path, competition_id: &str, ids: &[i64]) {
        let store = Store::open(path.to_str().unwrap()).unwrap();
        store.set_setting("competition_id", competition_id).unwrap();
        drop(store);
        let c = rusqlite::Connection::open(path).unwrap();
        for id in ids {
            c.execute(
                "INSERT INTO punches (id, card_id, station, time_s, source, competition_id) VALUES (?1, ?2, 31, 36000, '10', ?3)",
                rusqlite::params![id, 1000 + id, competition_id],
            )
            .unwrap();
        }
    }

    /// A 0.4.x lora-server punch buffer: `unsent` rows not pushed yet, `sent` pushed.
    fn lora_db(path: &Path, competition_id: Option<&str>, unsent: &[u32], sent: &[u32]) {
        let c = rusqlite::Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE punches (id INTEGER PRIMARY KEY AUTOINCREMENT, card_id INTEGER NOT NULL, station INTEGER NOT NULL,
                 time_s INTEGER NOT NULL, source TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings VALUES ('expected_nodes', '10,11'), ('test_card_id', '511764'), ('base_tx_power_dbm', '14');",
        )
        .unwrap();
        if let Some(id) = competition_id {
            c.execute("INSERT INTO settings VALUES ('competition_id', ?1)", [id]).unwrap();
        }
        for (card, was_sent) in unsent.iter().map(|c| (c, 0)).chain(sent.iter().map(|c| (c, 1))) {
            c.execute(
                "INSERT INTO punches (card_id, station, time_s, source, sent, created_at) VALUES (?1, 32, 36100, '11', ?2, 1765219445)",
                rusqlite::params![card, was_sent],
            )
            .unwrap();
        }
    }

    #[test]
    fn roc_ids_and_fetch_state_preserved() {
        let d = dir("ids");
        roc_db(&d.join("roc.db"), "a", &[1, 2, 5]);
        let new = d.join("loc.db");
        let report = import_legacy(&new, Some(&d.join("roc.db")), None, "env").unwrap().unwrap();
        assert_eq!(report.roc_punches, 3);
        let store = Store::open(new.to_str().unwrap()).unwrap();
        let ids: Vec<i64> = store.since(0, "a").unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![1, 2, 5]);
        assert_eq!(store.since(0, "a").unwrap()[2].card_id, 1005);
        assert_eq!(store.record(9, 31, 1, "10", "a").unwrap(), 6, "ids continue after the highest");
    }

    #[test]
    fn ids_never_reused_after_cleared_top_punches() {
        // MeOS fetched up to id 10, then ids 6-10 were cleared: the next punch
        // must still get 11, or MeOS (polling lastId=10) never sees it.
        let d = dir("seq");
        roc_db(&d.join("roc.db"), "a", &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        rusqlite::Connection::open(d.join("roc.db")).unwrap().execute("DELETE FROM punches WHERE id > 5", []).unwrap();
        let new = d.join("loc.db");
        import_legacy(&new, Some(&d.join("roc.db")), None, "env").unwrap().unwrap();
        let store = Store::open(new.to_str().unwrap()).unwrap();
        assert_eq!(store.record(9, 31, 1, "10", "a").unwrap(), 11);
    }

    #[test]
    fn roc_effective_id_wins_over_lora_saved_one() {
        // roc-server ran on its env value ("race", now LOC_COMPETITION_ID) and
        // never saved one; lora-server's page had saved "old".
        let d = dir("effective");
        let store = Store::open(d.join("roc.db").to_str().unwrap()).unwrap();
        drop(store);
        lora_db(&d.join("lora.db"), Some("old"), &[7001], &[]);
        let new = d.join("loc.db");
        let report = import_legacy(&new, Some(&d.join("roc.db")), Some(&d.join("lora.db")), "race").unwrap().unwrap();
        assert_eq!(report.competition_id, "race");
        assert_eq!(report.lora_competition_id.as_deref(), Some("old"), "the mismatch is reported");
        let store = Store::open(new.to_str().unwrap()).unwrap();
        assert_eq!(store.since(0, "race").unwrap().len(), 1);
        assert_eq!(store.get_setting("competition_id").unwrap(), None, "nothing saved: LOC_COMPETITION_ID stays in charge");
    }

    #[test]
    fn unpushed_lora_rows_go_under_roc_competition() {
        let d = dir("unpushed");
        roc_db(&d.join("roc.db"), "a", &[1]);
        lora_db(&d.join("lora.db"), Some("b"), &[7001, 7002], &[7003]);
        let new = d.join("loc.db");
        let report = import_legacy(&new, Some(&d.join("roc.db")), Some(&d.join("lora.db")), "env").unwrap().unwrap();
        assert_eq!(report.lora_unpushed, 2);
        assert_eq!(report.competition_id, "a");
        assert_eq!(report.lora_competition_id.as_deref(), Some("b"));
        let store = Store::open(new.to_str().unwrap()).unwrap();
        let cards: Vec<u32> = store.since(0, "a").unwrap().iter().map(|p| p.card_id).collect();
        assert_eq!(cards, vec![1001, 7001, 7002]);
        assert_eq!(store.get_setting("competition_id").unwrap().as_deref(), Some("a"));
        assert_eq!(store.get_setting("expected_nodes").unwrap().as_deref(), Some("10,11"));
        assert_eq!(store.get_setting("test_card_id").unwrap().as_deref(), Some("511764"));
        assert_eq!(store.get_setting("base_tx_power_dbm").unwrap().as_deref(), Some("14"));
    }

    #[test]
    fn import_with_only_lora_buffer() {
        let d = dir("only-lora");
        lora_db(&d.join("lora.db"), None, &[7001], &[]);
        let new = d.join("loc.db");
        let report = import_legacy(&new, Some(&d.join("missing.db")), Some(&d.join("lora.db")), "env").unwrap().unwrap();
        assert_eq!((report.roc_punches, report.lora_unpushed), (0, 1));
        assert_eq!(report.competition_id, "env", "no saved ID anywhere: the configured one");
        assert_eq!(Store::open(new.to_str().unwrap()).unwrap().since(0, "env").unwrap().len(), 1);
    }

    #[test]
    fn skipped_when_new_db_exists_or_nothing_to_import() {
        let d = dir("skip");
        roc_db(&d.join("roc.db"), "a", &[1]);
        let new = d.join("loc.db");
        Store::open(new.to_str().unwrap()).unwrap();
        assert!(import_legacy(&new, Some(&d.join("roc.db")), None, "env").unwrap().is_none());
        assert!(Store::open(new.to_str().unwrap()).unwrap().since(0, "a").unwrap().is_empty(), "untouched");
        let fresh = d.join("fresh.db");
        assert!(import_legacy(&fresh, Some(&d.join("no.db")), Some(&d.join("no2.db")), "env").unwrap().is_none());
        assert!(!fresh.exists());
    }

    #[test]
    fn corrupt_old_file_refuses_and_leaves_nothing() {
        let d = dir("corrupt");
        std::fs::write(d.join("roc.db"), b"this is not a database at all, just bytes......................").unwrap();
        let new = d.join("loc.db");
        assert!(import_legacy(&new, Some(&d.join("roc.db")), None, "env").is_err());
        assert!(!new.exists());
        assert!(!d.join("loc.db.importing").exists());
    }
}
