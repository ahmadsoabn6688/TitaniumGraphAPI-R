//! Captures the statements the gateway logs (server.debug) in a test.

use std::sync::Arc;

use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::DefaultGuard;
use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber};

/// One logged statement: its text and its rendered arguments.
#[derive(Clone, Debug, Default)]
pub(super) struct Statement {
    pub sql: String,
    pub args: String,
}

/// The statements logged on this thread (so by a `#[tokio::test]`, which runs
/// everything on one) while it lives. Needs `server: {debug: true}`.
pub(super) struct SqlLog {
    seen: Arc<Mutex<Vec<Statement>>>,
    _guard: DefaultGuard,
}

impl SqlLog {
    pub fn start() -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let guard = tracing::subscriber::set_default(Capture(seen.clone()));
        Self { seen, _guard: guard }
    }
    /// The statements logged since the last call.
    pub fn take(&self) -> Vec<Statement> {
        std::mem::take(&mut self.seen.lock())
    }
}

struct Capture(Arc<Mutex<Vec<Statement>>>);

impl Visit for Statement {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "query" => self.sql = value.to_owned(),
            "args" => self.args = value.to_owned(),
            _ => {}
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

impl Subscriber for Capture {
    // Tests run in parallel, each with its own thread-local capture; tracing
    // caches per call site and level across threads. Ask every time, and for
    // every level, so that no other test's capture coming or going hides a
    // statement from this one.
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::TRACE)
    }
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        m.target().starts_with("gqlgate_schema")
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, e: &Event<'_>) {
        let mut s = Statement::default();
        e.record(&mut s);
        if !s.sql.is_empty() {
            self.0.lock().push(s);
        }
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}
