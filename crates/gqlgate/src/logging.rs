//! Log output: one line per event on stderr.

use std::io::{self, IsTerminal};
use std::sync::OnceLock;

use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::reload::{self, Handle};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Registry, fmt};

/// Set while the level follows `server.debug`.
static LEVEL: OnceLock<Handle<EnvFilter, Registry>> = OnceLock::new();

/// Sends the gateway's logs to stderr, at debug level when `debug` (the
/// config's `server.debug`) is set. `RUST_LOG` overrides the level and
/// `GQLGATE_LOG_FORMAT=json` switches to JSON lines. Does nothing when the
/// application already installed a `tracing` subscriber; [`run`](crate::run)
/// calls it.
pub fn init_logging(debug: bool) {
    let custom = std::env::var("RUST_LOG").ok().filter(|v| !v.trim().is_empty());
    let (filter, bad) = match custom.as_deref().map(EnvFilter::try_new) {
        Some(Ok(filter)) => (filter, None),
        Some(Err(err)) => (default_filter(debug), Some(err)),
        None => (default_filter(debug), None),
    };
    let follows_config = custom.is_none() || bad.is_some();

    let (filter, handle) = reload::Layer::new(filter);
    let lines = fmt::layer().with_writer(io::stderr);
    let lines = if std::env::var("GQLGATE_LOG_FORMAT").is_ok_and(|v| v.eq_ignore_ascii_case("json")) {
        lines.json().flatten_event(true).boxed()
    } else {
        lines.compact().with_target(false).with_ansi(io::stderr().is_terminal()).boxed()
    };
    if tracing_subscriber::registry().with(filter).with(lines).try_init().is_err() {
        return;
    }
    if follows_config {
        _ = LEVEL.set(handle);
    }
    if let Some(err) = bad {
        tracing::warn!(err = %err, "ignoring an invalid RUST_LOG");
    }
}

/// Applies a changed `server.debug` after a hot reload.
pub(crate) fn set_debug(debug: bool) {
    if let Some(level) = LEVEL.get() {
        _ = level.reload(default_filter(debug));
    }
}

/// The gateway's own crates (gqlgate, gqlgate_schema, ...) at info or debug,
/// everything else only from warnings up.
fn default_filter(debug: bool) -> EnvFilter {
    EnvFilter::new(if debug { "warn,gqlgate=debug" } else { "warn,gqlgate=info" })
}
