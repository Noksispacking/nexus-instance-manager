//! Observed history in SQLite: events for the service and each instance, and
//! samples of the service's own resource use.

use std::path::Path;
use std::time::Duration;

use nim_core::history::{
    Event, EventKind, KnownSession, KnownSessions, Report, Usage, build_report,
};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::StoreError;

/// 1: events and usage. 2: events.logon_ms.
const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    instance TEXT,
    kind TEXT NOT NULL,
    session INTEGER,
    detail TEXT,
    logon_ms INTEGER
);
CREATE INDEX IF NOT EXISTS events_at ON events (at_ms);
CREATE TABLE IF NOT EXISTS usage (
    at_ms INTEGER NOT NULL,
    working_set INTEGER NOT NULL,
    private_bytes INTEGER NOT NULL,
    handles INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS usage_at ON usage (at_ms);
";

fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool, StoreError> {
    let found: Option<i64> = db
        .query_row(
            "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

const EVENT_COLUMNS: &str = "at_ms, instance, kind, session, detail, logon_ms";

pub struct History {
    db: Connection,
}

impl History {
    /// Opens or creates the database.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::setup(Connection::open(path)?)
    }

    /// A database that lives only in memory, for tests.
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::setup(Connection::open_in_memory()?)
    }

    fn setup(mut db: Connection) -> Result<Self, StoreError> {
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        Self::migrate(&mut db)?;
        Ok(Self { db })
    }

    /// Brings the schema up to date in one transaction: a crash part way
    /// leaves the database as it was. Each step also checks what is there,
    /// so a database left half upgraded by an older NIM is finished too.
    fn migrate(db: &mut Connection) -> Result<(), StoreError> {
        let migration = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = migration.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::Schema(format!(
                "the history database was made by a newer NIM (schema {version}, this build knows {SCHEMA_VERSION})"
            )));
        }
        migration.execute_batch(SCHEMA)?;
        if !has_column(&migration, "events", "logon_ms")? {
            migration.execute_batch("ALTER TABLE events ADD COLUMN logon_ms INTEGER")?;
        }
        migration.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        migration.commit()?;
        Ok(())
    }

    pub fn record(&self, event: &Event) -> Result<(), StoreError> {
        self.db
            .prepare_cached(
                "INSERT INTO events (at_ms, instance, kind, session, detail, logon_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                event.at_ms,
                event.instance,
                event.kind.as_str(),
                event.session,
                event.detail,
                event.logon_ms
            ])?;
        Ok(())
    }

    pub fn record_usage(&self, usage: &Usage) -> Result<(), StoreError> {
        self.db
            .prepare_cached(
                "INSERT INTO usage (at_ms, working_set, private_bytes, handles) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                usage.at_ms,
                usage.working_set as i64,
                usage.private_bytes as i64,
                usage.handles
            ])?;
        Ok(())
    }

    /// The time of the newest event or usage sample: the last sign of life of
    /// whichever run wrote it.
    pub fn last_activity_ms(&self) -> Result<Option<i64>, StoreError> {
        Ok(self.db.query_row(
            "SELECT MAX(m) FROM (SELECT MAX(at_ms) AS m FROM events UNION ALL SELECT MAX(at_ms) FROM usage)",
            [],
            |row| row.get(0),
        )?)
    }

    /// The kind of the newest service-wide event.
    pub fn last_service_event(&self) -> Result<Option<EventKind>, StoreError> {
        let kind: Option<String> = self
            .db
            .query_row(
                "SELECT kind FROM events WHERE instance IS NULL ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(kind.as_deref().and_then(EventKind::parse))
    }

    /// Each instance's session as last recorded, for a watcher starting up: so a
    /// session that ended while the service was not running is still noticed.
    pub fn known_sessions(&self) -> Result<KnownSessions, StoreError> {
        let latest = self.events(
            &format!(
                "SELECT {EVENT_COLUMNS} FROM events WHERE id IN \
                 (SELECT MAX(id) FROM events \
                  WHERE instance IS NOT NULL AND kind IN ('session_on', 'session_changed', 'session_off') \
                  GROUP BY instance)"
            ),
            [],
        )?;
        Ok(latest
            .into_iter()
            .filter(|e| e.kind != EventKind::SessionOff)
            .filter_map(|e| {
                let known = KnownSession {
                    id: e.session?,
                    logon_ms: e.logon_ms,
                    state: String::new(),
                };
                Some((e.instance?, known))
            })
            .collect())
    }

    /// The newest `limit` events, newest first.
    pub fn recent(&self, limit: u32) -> Result<Vec<Event>, StoreError> {
        self.events(
            &format!("SELECT {EVENT_COLUMNS} FROM events ORDER BY at_ms DESC, id DESC LIMIT ?1"),
            params![limit],
        )
    }

    /// Builds the soak report for `names` over `from_ms..to_ms`.
    pub fn report(&self, names: &[String], from_ms: i64, to_ms: i64) -> Result<Report, StoreError> {
        let prior = self.events(
            &format!(
                "SELECT {EVENT_COLUMNS} FROM events WHERE id IN \
                 (SELECT MAX(id) FROM events WHERE at_ms < ?1 GROUP BY instance, kind) \
                 ORDER BY at_ms, id"
            ),
            params![from_ms],
        )?;
        let window = self.events(
            &format!(
                "SELECT {EVENT_COLUMNS} FROM events WHERE at_ms >= ?1 AND at_ms <= ?2 ORDER BY at_ms, id"
            ),
            params![from_ms, to_ms],
        )?;
        let samples = self
            .db
            .prepare_cached(
                "SELECT at_ms, working_set, private_bytes, handles FROM usage \
                 WHERE at_ms >= ?1 AND at_ms <= ?2 ORDER BY at_ms",
            )?
            .query_map(params![from_ms, to_ms], |row| {
                Ok(Usage {
                    at_ms: row.get(0)?,
                    working_set: row.get::<_, i64>(1)?.max(0) as u64,
                    private_bytes: row.get::<_, i64>(2)?.max(0) as u64,
                    handles: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(build_report(
            names, &prior, &window, &samples, from_ms, to_ms,
        ))
    }

    /// Deletes events and samples older than `before_ms`. Returns how many rows went.
    pub fn prune(&self, before_ms: i64) -> Result<usize, StoreError> {
        let events = self
            .db
            .execute("DELETE FROM events WHERE at_ms < ?1", params![before_ms])?;
        let samples = self
            .db
            .execute("DELETE FROM usage WHERE at_ms < ?1", params![before_ms])?;
        Ok(events + samples)
    }

    fn events(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Event>, StoreError> {
        let mut statement = self.db.prepare_cached(sql)?;
        let rows = statement.query_map(params, event_from_row)?;
        let mut events = Vec::new();
        for row in rows {
            // Kinds written by a newer NIM are skipped.
            if let Some(event) = row? {
                events.push(event);
            }
        }
        Ok(events)
    }
}

fn event_from_row(row: &Row<'_>) -> rusqlite::Result<Option<Event>> {
    let kind: String = row.get(2)?;
    let Some(kind) = EventKind::parse(&kind) else {
        return Ok(None);
    };
    Ok(Some(Event {
        at_ms: row.get(0)?,
        instance: row.get(1)?,
        kind,
        session: row.get(3)?,
        logon_ms: row.get(5)?,
        detail: row.get(4)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nim_core::history::Verdict;

    const HOUR: i64 = 3_600_000;

    fn on(at: i64, name: &str, kind: EventKind) -> Event {
        Event::new(at, kind).instance(name)
    }

    #[test]
    fn records_and_lists_newest_first() {
        let history = History::in_memory().unwrap();
        assert_eq!(history.last_activity_ms().unwrap(), None);
        history
            .record(&Event::new(1, EventKind::ServiceStarted))
            .unwrap();
        history
            .record(
                &on(2, "a", EventKind::SessionOn)
                    .session(Some(3))
                    .logon(Some(7)),
            )
            .unwrap();
        history
            .record(&on(3, "a", EventKind::Lost).detail("reset"))
            .unwrap();
        let recent = history.recent(2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].kind, EventKind::Lost);
        assert_eq!(recent[0].detail.as_deref(), Some("reset"));
        assert_eq!(recent[1].session, Some(3));
        assert_eq!(recent[1].logon_ms, Some(7));
        assert_eq!(recent[1].instance.as_deref(), Some("a"));
        assert_eq!(
            history.last_service_event().unwrap(),
            Some(EventKind::ServiceStarted)
        );
        assert_eq!(history.last_activity_ms().unwrap(), Some(3));
    }

    #[test]
    fn last_activity_includes_usage_samples() {
        let history = History::in_memory().unwrap();
        history
            .record(&Event::new(5, EventKind::ServiceStarted))
            .unwrap();
        history
            .record_usage(&Usage {
                at_ms: 9,
                working_set: 1,
                private_bytes: 2,
                handles: 3,
            })
            .unwrap();
        assert_eq!(history.last_activity_ms().unwrap(), Some(9));
    }

    #[test]
    fn report_uses_state_from_before_the_window() {
        let history = History::in_memory().unwrap();
        // Long before the window: started, several reconnects, all in the same session.
        history
            .record(&on(-10 * HOUR, "a", EventKind::Started))
            .unwrap();
        history
            .record(
                &on(-10 * HOUR, "a", EventKind::SessionOn)
                    .session(Some(2))
                    .logon(Some(1)),
            )
            .unwrap();
        for i in 0..5 {
            let at = -9 * HOUR + i * HOUR;
            history.record(&on(at, "a", EventKind::Lost)).unwrap();
            history
                .record(&on(at + 1_000, "a", EventKind::Connected))
                .unwrap();
        }
        history
            .record(&on(HOUR, "a", EventKind::Lost).detail("reset"))
            .unwrap();
        history
            .record(&on(HOUR + 5_000, "a", EventKind::Connected))
            .unwrap();
        let report = history.report(&["a".into()], 0, 24 * HOUR).unwrap();
        let a = &report.instances[0];
        assert_eq!(a.running_ms, 24 * HOUR);
        assert_eq!(a.drops, 1);
        assert_eq!(a.longest_outage_ms, 5_000);
        assert_eq!(a.sessions_lost, 0);
        assert_eq!(a.verdict(report.window_ms()), Verdict::Pass);
    }

    #[test]
    fn report_includes_usage_in_the_window() {
        let history = History::in_memory().unwrap();
        for (at, private_bytes) in [(-1, 1), (0, 10), (HOUR, 30), (2 * HOUR, 20), (3 * HOUR, 99)] {
            history
                .record_usage(&Usage {
                    at_ms: at,
                    working_set: 5,
                    private_bytes,
                    handles: 7,
                })
                .unwrap();
        }
        let report = history.report(&[], 0, 2 * HOUR).unwrap();
        assert_eq!(report.service.first.unwrap().private_bytes, 10);
        assert_eq!(report.service.last.unwrap().private_bytes, 20);
        assert_eq!(report.service.peak_private_bytes, 30);
    }

    #[test]
    fn prunes_old_rows() {
        let history = History::in_memory().unwrap();
        history
            .record(&Event::new(1, EventKind::ServiceStarted))
            .unwrap();
        history
            .record(&Event::new(10, EventKind::ServiceStopping))
            .unwrap();
        history
            .record_usage(&Usage {
                at_ms: 2,
                working_set: 0,
                private_bytes: 0,
                handles: 0,
            })
            .unwrap();
        assert_eq!(history.prune(5).unwrap(), 2);
        assert_eq!(history.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn known_sessions_are_the_latest_still_signed_in() {
        let history = History::in_memory().unwrap();
        let session = |at, name: &str, kind, id, logon| {
            history
                .record(&on(at, name, kind).session(Some(id)).logon(Some(logon)))
                .unwrap();
        };
        session(1, "a", EventKind::SessionOn, 2, 10);
        session(2, "b", EventKind::SessionOn, 3, 11);
        session(3, "b", EventKind::SessionOff, 3, 11);
        session(4, "c", EventKind::SessionOn, 4, 12);
        session(5, "c", EventKind::SessionChanged, 4, 12);
        history.record(&on(6, "a", EventKind::Lost)).unwrap();
        let known = history.known_sessions().unwrap();
        assert_eq!(known.len(), 2);
        assert_eq!((known["a"].id, known["a"].logon_ms), (2, Some(10)));
        assert_eq!(known["c"].id, 4);
        assert!(known["c"].state.is_empty());
    }

    #[test]
    fn upgrades_a_version_1_database() {
        let dir = std::env::temp_dir().join(format!("nim-history-v1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.db");
        let _ = std::fs::remove_file(&path);
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, instance TEXT, \
                 kind TEXT NOT NULL, session INTEGER, detail TEXT);
                 INSERT INTO events (at_ms, kind) VALUES (1, 'service_started');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let history = History::open(&path).unwrap();
        history
            .record(
                &on(2, "a", EventKind::SessionOn)
                    .session(Some(2))
                    .logon(Some(9)),
            )
            .unwrap();
        let recent = history.recent(10).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].logon_ms, Some(9));
        assert_eq!(recent[1].logon_ms, None);
    }

    /// A version 1 database whose upgrade stopped after adding the column but
    /// before recording the version (an older NIM did the two separately).
    #[test]
    fn finishes_a_half_done_upgrade() {
        let dir = std::env::temp_dir().join(format!("nim-history-torn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.db");
        let _ = std::fs::remove_file(&path);
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, instance TEXT, \
                 kind TEXT NOT NULL, session INTEGER, detail TEXT);
                 INSERT INTO events (at_ms, kind) VALUES (1, 'service_started');
                 ALTER TABLE events ADD COLUMN logon_ms INTEGER;
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let history = History::open(&path).unwrap();
        let version: i64 = history
            .db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(history.recent(10).unwrap().len(), 1);
        drop(history);
        // And opens again.
        History::open(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A migration that fails changes nothing: the database still opens as
    /// it was, with its version unchanged.
    #[test]
    fn a_failed_migration_changes_nothing() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE events (id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, instance TEXT, \
             kind TEXT NOT NULL, session INTEGER, detail TEXT);
             CREATE VIEW usage AS SELECT 1;
             PRAGMA user_version = 1;",
        )
        .unwrap();
        // `usage` exists as a view, so creating its index fails part way.
        assert!(History::migrate(&mut db).is_err());
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        assert!(!has_column(&db, "events", "logon_ms").unwrap());
    }

    #[test]
    fn skips_kinds_it_does_not_know() {
        let history = History::in_memory().unwrap();
        history
            .db
            .execute(
                "INSERT INTO events (at_ms, kind) VALUES (1, 'from_the_future')",
                [],
            )
            .unwrap();
        history
            .record(&Event::new(2, EventKind::ServiceStarted))
            .unwrap();
        assert_eq!(history.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn persists_and_refuses_newer_schemas() {
        let dir = std::env::temp_dir().join(format!("nim-history-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.db");
        let _ = std::fs::remove_file(&path);
        {
            let history = History::open(&path).unwrap();
            history
                .record(&Event::new(1, EventKind::ServiceStarted))
                .unwrap();
        }
        let history = History::open(&path).unwrap();
        assert_eq!(history.recent(10).unwrap().len(), 1);
        history
            .db
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(history);
        assert!(matches!(History::open(&path), Err(StoreError::Schema(_))));
    }
}
