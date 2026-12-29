//! Records what happens to the service and its instances, and answers questions
//! about it. Recording problems are logged and never stop the service.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use nim_core::history::{Event, EventKind, KnownSessions, Report, Usage};
use nim_rdp::supervisor::LinkEvent;
use nim_store::StoreError;
use nim_store::history::History;
use tracing::{info, warn};

/// How long events and samples are kept.
pub const KEEP_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub struct Recorder {
    db: Option<Mutex<History>>,
    /// The last failure recorded per instance, so an outage with the same error on
    /// every attempt is recorded once.
    last_failure: Mutex<HashMap<String, String>>,
}

impl Recorder {
    pub fn open(path: &Path) -> Self {
        let db = match History::open(path) {
            Ok(history) => Some(Mutex::new(history)),
            Err(e) => {
                warn!("history is not being recorded: {e}");
                None
            }
        };
        Self {
            db,
            last_failure: Mutex::new(HashMap::new()),
        }
    }

    fn with<T>(&self, job: impl FnOnce(&History) -> Result<T, StoreError>) -> Result<T, String> {
        let _span = tracing::trace_span!("history").entered();
        let db = self
            .db
            .as_ref()
            .ok_or("the history database could not be opened; see the service log")?;
        let db = db.lock().unwrap_or_else(|e| e.into_inner());
        job(&db).map_err(|e| e.to_string())
    }

    pub fn record(&self, event: Event) {
        if let Err(e) = self.with(|history| history.record(&event)) {
            warn!("cannot record {}: {e}", event.kind.as_str());
        }
    }

    /// Records the start, and a crash first if the previous run never recorded stopping.
    pub fn service_started(&self) {
        let now = now_ms();
        let previous = self.with(|h| Ok((h.last_service_event()?, h.last_activity_ms()?)));
        if let Ok((Some(EventKind::ServiceStarted), Some(last))) = previous {
            warn!("the previous run ended without stopping");
            self.record(Event::new(last.min(now), EventKind::ServiceCrashed));
        }
        self.record(Event::new(now, EventKind::ServiceStarted).detail(nim_core::VERSION));
        self.prune();
    }

    pub fn service_stopping(&self) {
        self.record(Event::new(now_ms(), EventKind::ServiceStopping));
    }

    pub fn instance(&self, name: &str, kind: EventKind, detail: Option<&str>) {
        let mut event = Event::new(now_ms(), kind).instance(name);
        event.detail = detail.map(str::to_owned);
        self.record(event);
    }

    /// Connection events. Whether Windows signed the session in is recorded by the
    /// session watcher, which sees it happen.
    pub fn link(&self, name: &str, event: LinkEvent<'_>) {
        let mut failures = self.last_failure.lock().unwrap_or_else(|e| e.into_inner());
        let event = match event {
            LinkEvent::Connected => {
                failures.remove(name);
                Event::new(now_ms(), EventKind::Connected).instance(name)
            }
            LinkEvent::Lost { error } => {
                failures.insert(name.to_owned(), error.to_owned());
                Event::new(now_ms(), EventKind::Lost)
                    .instance(name)
                    .detail(error)
            }
            LinkEvent::Held { error } => {
                failures.remove(name);
                Event::new(now_ms(), EventKind::Lost)
                    .instance(name)
                    .detail(format!(
                        "{error}; not reconnected, as that would take the session back \
                         (start the instance to connect it again)"
                    ))
            }
            LinkEvent::Failed { attempt, error } => {
                if failures.get(name).is_some_and(|last| last == error) {
                    return;
                }
                failures.insert(name.to_owned(), error.to_owned());
                Event::new(now_ms(), EventKind::Failed)
                    .instance(name)
                    .detail(format!("attempt {attempt}: {error}"))
            }
        };
        drop(failures);
        self.record(event);
    }

    pub fn usage(&self) {
        match nim_win::process::current() {
            Ok(usage) => {
                let usage = Usage {
                    at_ms: now_ms(),
                    working_set: usage.working_set,
                    private_bytes: usage.private_bytes,
                    handles: usage.handles,
                };
                if let Err(e) = self.with(|history| history.record_usage(&usage)) {
                    warn!("cannot record resource use: {e}");
                }
            }
            Err(e) => warn!("cannot read the service's resource use: {e}"),
        }
    }

    pub fn prune(&self) {
        match self.with(|history| history.prune(now_ms() - KEEP_DAYS * DAY_MS)) {
            Ok(0) => {}
            Ok(rows) => info!(rows, "pruned history older than {KEEP_DAYS} days"),
            Err(e) => warn!("cannot prune history: {e}"),
        }
    }

    pub fn report(&self, names: &[String], hours: u32) -> Result<Report, String> {
        let to = now_ms();
        let from = to - i64::from(hours) * 3_600_000;
        self.with(|history| history.report(names, from, to))
    }

    /// Each instance's session as last recorded; empty if the history is unavailable.
    pub fn known_sessions(&self) -> KnownSessions {
        self.with(History::known_sessions).unwrap_or_else(|e| {
            warn!("cannot read the last known sessions: {e}");
            KnownSessions::new()
        })
    }

    pub fn recent(&self, limit: u32) -> Result<Vec<Event>, String> {
        self.with(|history| history.recent(limit))
    }
}
