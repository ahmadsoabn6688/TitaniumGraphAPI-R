use std::collections::BTreeMap;
use std::time::Duration;

use crate::config::{Config, default_int};
use crate::error::{ConfigError, bail};
use crate::gofmt::quote;
use crate::tables::{ROOT_AGGREGATE, ROOT_BY_PK, ROOT_CONNECTION, ROOT_LIST};
use crate::yaml::yaml_struct;

/// Live queries over WebSocket (the graphql-transport-ws protocol on
/// `server.path`). A subscription re-runs its query on an interval and pushes
/// the result only when it changed; which tables a role may subscribe to is
/// set per role with `select.subscribe`.
///
/// ```yaml
/// server:
///   subscriptions:
///     enabled: true                 # default true (nothing is subscribable until a role grants subscribe)
///     poll_interval_ms: 1000        # default interval
///     min_poll_interval_ms: 250     # bounds for every interval in the config
///     max_poll_interval_ms: 60000
///     max_connections: 1000         # initialised sockets per gateway (-1 = unlimited)
///     max_pending_connections: 100  # sockets still waiting for connection_init (-1 = unlimited)
///     max_connections_per_identity: 25    # initialised sockets per caller (-1 = unlimited)
///     max_subscriptions_per_connection: 100
///     max_subscriptions_per_identity: 200 # running operations per caller (-1 = unlimited)
///     max_concurrent_polls: 5       # executions at once (default max(1, max_open_conns/2))
///     connection_init_timeout_seconds: 10
///     keepalive_seconds: 30         # WebSocket ping interval (-1 = off)
///     ping_timeout_seconds: 10      # a ping unanswered this long closes the socket
///     reauth_interval_seconds: 10   # re-verify the token / role lookup this often
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Subscriptions {
    /// Turns the WebSocket endpoint and the Subscription root on. `None`
    /// (unset) = on.
    pub enabled: Option<bool>,
    /// The default polling interval of a subscription. Default 1000.
    pub poll_interval_ms: i64,
    /// `min_poll_interval_ms` and `max_poll_interval_ms` bound every interval
    /// set in the config (the default and the per-table overrides). Defaults
    /// 250 and 60000.
    pub min_poll_interval_ms: i64,
    pub max_poll_interval_ms: i64,
    /// Caps the initialised (acknowledged) WebSocket connections of the
    /// gateway; a connection_init over the cap is closed with 1013. Default
    /// 1000; -1 = unlimited.
    pub max_connections: i64,
    /// Caps the sockets that are upgraded but have not completed
    /// connection_init yet (unauthenticated); further upgrades get HTTP 503.
    /// Default 100; -1 = unlimited.
    pub max_pending_connections: i64,
    /// Caps the initialised connections of one caller: the token's sub claim,
    /// or for a caller without one (the anonymous role) the role plus the
    /// client address. Default 25; -1 = unlimited.
    pub max_connections_per_identity: i64,
    /// Caps the operations running at once on one socket
    /// (`max_subscriptions_per_connection`). Default 100.
    pub max_per_connection: i64,
    /// Caps the operations running at once over all the sockets of one caller
    /// (`max_subscriptions_per_identity`). Default 200; -1 = unlimited.
    pub max_per_identity: i64,
    /// Caps the WebSocket executions (subscription polls, queries and
    /// mutations sent over a socket) running at once across the gateway, so
    /// live queries cannot take every pooled connection from HTTP requests; a
    /// poll waits its turn. A query counts as server.max_parallel_root_fields
    /// executions. 0 (the default) picks max(1, database.max_open_conns/2);
    /// above 1 it must be less than database.max_open_conns; -1 = unlimited.
    pub max_concurrent_polls: i64,
    /// How long a client has to send connection_init after the upgrade.
    /// Default 10.
    pub connection_init_timeout_seconds: i64,
    /// The interval of WebSocket ping frames (`keepalive_seconds`). Default
    /// 30; -1 = no pings.
    pub keep_alive_seconds: i64,
    /// Closes a socket whose ping is not answered in time. Default 10.
    pub ping_timeout_seconds: i64,
    /// How often an open socket re-verifies its token and re-resolves its
    /// role (jwt.role_lookup, allowed roles); a failure closes the socket.
    /// Default 10.
    pub reauth_interval_seconds: i64,
}

/// The default of `server.subscriptions.poll_interval_ms`.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Overrides the polling interval of one table's (or native query's)
/// subscription fields:
///
/// ```yaml
/// tables:
///   posts:
///     subscriptions:
///       poll_interval_ms: 2000      # every subscription field of posts
///       root_fields:                # per field kind; wins over the above
///         aggregate: 10000
///         by_pk: 500
/// ```
///
/// Table kinds: by_pk, connection, aggregate, list and unique (every
/// `<t>_by_<unique key>` field). Native query kinds: list and connection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubscriptionPolling {
    pub poll_interval_ms: i64,
    pub root_fields: BTreeMap<String, i64>,
}

/// The subscription field kind a [`SubscriptionPolling`] may set besides the
/// root field kinds.
pub const SUBSCRIPTION_UNIQUE: &str = "unique";

/// The kinds accepted under `subscriptions.root_fields`.
const TABLE_SUBSCRIPTION_KINDS: &[&str] =
    &[ROOT_BY_PK, ROOT_CONNECTION, ROOT_AGGREGATE, ROOT_LIST, SUBSCRIPTION_UNIQUE];
const NATIVE_SUBSCRIPTION_KINDS: &[&str] = &[ROOT_LIST, ROOT_CONNECTION];

yaml_struct!(Subscriptions, "config.Subscriptions" {
    "enabled" => enabled,
    "poll_interval_ms" => poll_interval_ms,
    "min_poll_interval_ms" => min_poll_interval_ms,
    "max_poll_interval_ms" => max_poll_interval_ms,
    "max_connections" => max_connections,
    "max_pending_connections" => max_pending_connections,
    "max_connections_per_identity" => max_connections_per_identity,
    "max_subscriptions_per_connection" => max_per_connection,
    "max_subscriptions_per_identity" => max_per_identity,
    "max_concurrent_polls" => max_concurrent_polls,
    "connection_init_timeout_seconds" => connection_init_timeout_seconds,
    "keepalive_seconds" => keep_alive_seconds,
    "ping_timeout_seconds" => ping_timeout_seconds,
    "reauth_interval_seconds" => reauth_interval_seconds,
});
yaml_struct!(SubscriptionPolling, "config.SubscriptionPolling" {
    "poll_interval_ms" => poll_interval_ms,
    "root_fields" => root_fields,
});

/// A positive number of milliseconds as a duration.
fn positive_ms(ms: i64) -> Option<Duration> {
    u64::try_from(ms).ok().filter(|ms| *ms > 0).map(Duration::from_millis)
}

impl SubscriptionPolling {
    /// The interval of one field kind: the kind's own entry, else the
    /// poll_interval_ms of the entry, else `default`.
    pub fn interval(&self, kind: &str, default: Duration) -> Duration {
        let own = self.root_fields.get(kind).copied().and_then(positive_ms);
        own.or_else(|| positive_ms(self.poll_interval_ms)).unwrap_or(default)
    }

    /// [`Self::interval`] of an optional entry; without one, `default`.
    pub fn interval_or(polling: Option<&Self>, kind: &str, default: Duration) -> Duration {
        polling.map_or(default, |p| p.interval(kind, default))
    }
}

impl Subscriptions {
    /// Whether subscriptions are enabled.
    pub fn on(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// The default polling interval ([`DEFAULT_POLL_INTERVAL`] when unset, as
    /// in a config built in code without `parse`).
    pub fn poll_interval(&self) -> Duration {
        positive_ms(self.poll_interval_ms).unwrap_or(DEFAULT_POLL_INTERVAL)
    }

    pub(crate) fn apply_defaults(&mut self, max_open_conns: i64) {
        default_int(&mut self.max_concurrent_polls, (max_open_conns / 2).max(1));
        default_int(&mut self.poll_interval_ms, 1000);
        default_int(&mut self.min_poll_interval_ms, 250);
        default_int(&mut self.max_poll_interval_ms, 60000);
        default_int(&mut self.max_connections, 1000);
        default_int(&mut self.max_pending_connections, 100);
        default_int(&mut self.max_connections_per_identity, 25);
        default_int(&mut self.max_per_connection, 100);
        default_int(&mut self.max_per_identity, 200);
        default_int(&mut self.connection_init_timeout_seconds, 10);
        default_int(&mut self.keep_alive_seconds, 30);
        default_int(&mut self.ping_timeout_seconds, 10);
        default_int(&mut self.reauth_interval_seconds, 10);
    }

    fn check_interval(&self, at: &str, ms: i64) -> Result<(), ConfigError> {
        let (min, max) = (self.min_poll_interval_ms, self.max_poll_interval_ms);
        if ms < min || ms > max {
            bail!(
                "{at} ({ms}) must be between server.subscriptions.min_poll_interval_ms ({min}) and max_poll_interval_ms ({max})"
            );
        }
        Ok(())
    }

    fn check_polling(&self, at: &str, p: &SubscriptionPolling, kinds: &[&str]) -> Result<(), ConfigError> {
        if p.poll_interval_ms != 0 {
            self.check_interval(&format!("{at}.poll_interval_ms"), p.poll_interval_ms)?;
        }
        for (kind, ms) in &p.root_fields {
            if !kinds.contains(&kind.as_str()) {
                bail!("{at}.root_fields: unknown field kind {} (one of [{}])", quote(kind), kinds.join(" "));
            }
            self.check_interval(&format!("{at}.root_fields.{kind}"), *ms)?;
        }
        Ok(())
    }
}

impl Config {
    /// Checks server.subscriptions, the per-table and per-native-query polling
    /// overrides, and that subscribe is only granted on select.
    pub(crate) fn validate_subscriptions(&self) -> Result<(), ConfigError> {
        const W: &str = "server.subscriptions";
        let s = &self.server.subscriptions;
        if s.min_poll_interval_ms < 1 {
            bail!("{W}.min_poll_interval_ms must be >= 1");
        }
        if s.max_poll_interval_ms < s.min_poll_interval_ms {
            bail!(
                "{W}.max_poll_interval_ms ({}) is below min_poll_interval_ms ({})",
                s.max_poll_interval_ms,
                s.min_poll_interval_ms
            );
        }
        s.check_interval(&format!("{W}.poll_interval_ms"), s.poll_interval_ms)?;
        for (key, v) in [
            ("max_connections", s.max_connections),
            ("max_pending_connections", s.max_pending_connections),
            ("max_connections_per_identity", s.max_connections_per_identity),
            ("max_subscriptions_per_identity", s.max_per_identity),
            ("max_concurrent_polls", s.max_concurrent_polls),
        ] {
            if v < -1 {
                bail!("{W}.{key} must be > 0 (or -1 = unlimited)");
            }
        }
        let (polls, conns) = (s.max_concurrent_polls, self.database.max_open_conns);
        if polls > 1 && polls >= conns {
            // At least one pooled connection must stay free for HTTP requests
            // while every poll runs.
            bail!(
                "{W}.max_concurrent_polls ({polls}) must be less than database.max_open_conns ({conns}): polls could take every pooled connection"
            );
        }
        for (key, v) in [
            ("max_subscriptions_per_connection", s.max_per_connection),
            ("connection_init_timeout_seconds", s.connection_init_timeout_seconds),
            ("ping_timeout_seconds", s.ping_timeout_seconds),
            ("reauth_interval_seconds", s.reauth_interval_seconds),
        ] {
            if v < 1 {
                bail!("{W}.{key} must be >= 1");
            }
        }
        if s.keep_alive_seconds < -1 {
            bail!("{W}.keepalive_seconds must be > 0 (or -1 = no pings)");
        }

        for (table, tc) in &self.tables {
            if let Some(p) = tc.as_ref().and_then(|tc| tc.subscriptions.as_ref()) {
                s.check_polling(&format!("tables.{table}.subscriptions"), p, TABLE_SUBSCRIPTION_KINDS)?;
            }
        }
        for (query, nq) in &self.native_queries {
            if let Some(p) = nq.as_ref().and_then(|nq| nq.subscriptions.as_ref()) {
                s.check_polling(&format!("native_queries.{query}.subscriptions"), p, NATIVE_SUBSCRIPTION_KINDS)?;
            }
        }

        for (role, table, tp) in self.table_perms() {
            for (op, perm) in [("insert", &tp.insert), ("update", &tp.update), ("delete", &tp.delete)] {
                if perm.as_ref().is_some_and(|p| p.subscribe) {
                    bail!("role {}, table {}: subscribe applies to select only, not {op}", quote(role), quote(table));
                }
            }
        }
        Ok(())
    }
}
