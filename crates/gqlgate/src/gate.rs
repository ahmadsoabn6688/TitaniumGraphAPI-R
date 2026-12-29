use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};

use gqlgate_auth::{DbAllowedRoles, DbRoleResolver, RoleResolver, Verifier};
use gqlgate_catalog::{Catalog, load_with};
use gqlgate_config::{Config, format_duration};
use gqlgate_db::{Db, DbOptions, TlsMode};
use gqlgate_graphql::{ExecContext, Map};
use gqlgate_server::{Server, State};
use parking_lot::RwLock;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::error::{GateError, bail};
use crate::hooks::build_hooks;
use crate::lookup::{validate_allowed_roles, validate_role_lookup};
use crate::register::Registry;

const PING_TIMEOUT: Duration = Duration::from_secs(10);
const RELOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long open connections get to finish on shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// One config generation: the serving state plus what it was built from.
/// Swapped as a whole on reload.
struct Generation {
    cfg: Arc<Config>,
    catalog: Arc<Catalog>,
    state: Arc<State>,
    roles: usize,
}

/// A ready-to-serve GraphQL gateway over one database schema.
pub struct Gate {
    db: Db,
    registry: Registry,
    /// Routing (path, CORS, address) and the pool are fixed at open.
    static_cfg: Arc<Config>,
    /// For reloads; None disables them.
    config_path: Option<PathBuf>,
    /// What the config file looked like when it was read.
    config_stamp: Stamp,
    server: Arc<Server>,
    current: Arc<RwLock<Arc<Generation>>>,
    /// Serializes reloads.
    reloading: tokio::sync::Mutex<()>,
}

/// What [`Gate::open`] takes besides the config.
#[derive(Clone, Debug, Default)]
pub struct GateOptions {
    /// The config file, so the gate can reload it: on change when
    /// `server.hot_reload` is on, and through [`Gate::reload`].
    pub config_path: Option<PathBuf>,
    /// Custom hooks, fields and role resolution.
    pub registry: Registry,
}

impl Gate {
    /// Connects to the database, introspects the configured schema and builds
    /// one GraphQL schema per role.
    pub async fn open(cfg: Config, opts: GateOptions) -> Result<Arc<Gate>, GateError> {
        let stamp = match &opts.config_path {
            Some(path) => Stamp::of(path).await,
            None => Stamp::default(),
        };
        Self::open_stamped(Arc::new(cfg), opts, stamp).await
    }

    async fn open_stamped(cfg: Arc<Config>, opts: GateOptions, stamp: Stamp) -> Result<Arc<Gate>, GateError> {
        let db = Db::open(&cfg.database).map_err(|e| GateError::new(format_args!("open database: {e}")))?;
        let gate = Self::build(db.clone(), cfg, opts, stamp).await;
        if gate.is_err() {
            db.close().await;
        }
        gate
    }

    async fn build(db: Db, cfg: Arc<Config>, opts: GateOptions, stamp: Stamp) -> Result<Arc<Gate>, GateError> {
        let unreachable = match timeout(PING_TIMEOUT, db.ping()).await {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(_) => Some("context deadline exceeded".to_owned()),
        };
        if let Some(err) = unreachable {
            bail!("cannot reach database at {}:{}: {err}", cfg.database.host, cfg.database.port);
        }

        let first = build_generation(&db, &opts.registry, cfg.clone()).await?;
        let current = Arc::new(RwLock::new(Arc::new(first)));
        Ok(Arc::new_cyclic(|gate: &Weak<Gate>| {
            // Every request context carries the gate, for custom resolvers
            // (see `from_context`).
            let gate = gate.clone();
            let live = current.clone();
            let server = Server::new(
                &cfg,
                Arc::new(move || live.read().state.clone()),
                Arc::new(move |ctx| match gate.upgrade() {
                    Some(gate) => ctx.data(gate),
                    None => ctx,
                }),
            );
            Gate {
                db,
                registry: opts.registry,
                static_cfg: cfg,
                config_path: opts.config_path,
                config_stamp: stamp,
                server,
                current,
                reloading: Default::default(),
            }
        }))
    }

    fn generation(&self) -> Arc<Generation> {
        self.current.read().clone()
    }

    /// Re-reads the config file and rebuilds the schemas, roles and hook
    /// wiring in place, swapping them atomically so in-flight requests are
    /// unaffected. Connection settings and the listen host/port/path cannot
    /// change this way; a reload that alters them is rejected and the
    /// previous config keeps serving.
    pub async fn reload(&self) -> Result<(), GateError> {
        let Some(path) = &self.config_path else {
            bail!("reload: no config path (open with GateOptions.config_path)");
        };
        let _one_at_a_time = self.reloading.lock().await;

        let failed = |e: &dyn std::fmt::Display| GateError::new(format_args!("reload: {e}"));
        let cfg = Config::load(path).map_err(|e| failed(&e))?;
        reload_compatible(&self.static_cfg, &cfg)?;
        let next = build_generation(&self.db, &self.registry, Arc::new(cfg)).await.map_err(|e| failed(&e))?;
        let (roles, tables, debug) = (next.roles, next.catalog.table_order.len(), next.cfg.server.debug);
        *self.current.write() = Arc::new(next);
        crate::logging::set_debug(debug);
        tracing::info!(roles, tables, "config reloaded");
        Ok(())
    }

    /// The gate serving the current request; None outside one. Custom
    /// resolvers and hooks use it to reach the database pool
    /// ([`Gate::db`]) and to sign tokens.
    pub fn from_context(ctx: &ExecContext) -> Option<Arc<Gate>> {
        ctx.data::<Gate>()
    }

    /// The gateway's connection pool. Queries on it are NOT subject to RBAC.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Signs a JWT with the configured HS* secret, filling in iat/exp (24 h
    /// from now) when absent and iss/aud when configured: the same tokens the
    /// gateway verifies.
    pub fn sign_token(&self, claims: Map) -> Result<String, GateError> {
        // The current config, not the one at startup: a reload may have
        // changed the secret the verifier uses.
        gqlgate_auth::sign_token(&self.generation().cfg.jwt, claims).map_err(GateError::new)
    }

    /// The exposed table names of the current config generation.
    pub fn tables(&self) -> Vec<Arc<str>> {
        self.generation().catalog.table_order.clone()
    }

    /// The configured listen address.
    pub fn addr(&self) -> String {
        join_host_port(&self.static_cfg.server.host, self.static_cfg.server.port)
    }

    /// The HTTP side (GraphQL endpoint, GraphiQL, /healthz), whose `handle`
    /// can be embedded into an existing server.
    pub fn server(&self) -> &Arc<Server> {
        &self.server
    }

    /// Listens on the configured address and serves until `shutdown`.
    pub async fn listen_and_serve(
        self: &Arc<Self>,
        shutdown: impl Future<Output = ()> + Send,
    ) -> Result<(), GateError> {
        let addr = self.addr();
        let listener = TcpListener::bind(&addr).await.map_err(|e| {
            let reason = match e.kind() {
                io::ErrorKind::AddrInUse => "bind: address already in use".to_owned(),
                io::ErrorKind::PermissionDenied => "bind: permission denied".to_owned(),
                _ => e.to_string(),
            };
            GateError::new(format_args!("listen tcp {addr}: {reason}"))
        })?;
        self.serve(listener, shutdown).await
    }

    /// Serves until `shutdown` completes, then shuts down gracefully. When
    /// `server.hot_reload` is on and the config path is known, it also
    /// watches the config file and reloads on change.
    pub async fn serve(
        self: &Arc<Self>,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send,
    ) -> Result<(), GateError> {
        let server = &self.static_cfg.server;
        let addr = listener.local_addr().map_or_else(|_| self.addr(), |a| a.to_string());
        let watched = self.config_path.clone().filter(|_| server.hot_reload);
        {
            let live = self.generation();
            warn_development_settings(&live.cfg);
            tracing::info!(
                addr = %format_args!("http://{addr}{}", server.path),
                schema = %self.static_cfg.database.schema,
                tables = live.catalog.table_order.len(),
                roles = live.roles,
                graphiql = server.graphiql,
                hot_reload = watched.is_some(),
                "gqlgate listening"
            );
        }
        // Its own task, so that building schemas never stalls the accept
        // loop. Dropping the set stops it.
        let mut watcher = JoinSet::new();
        if let Some(path) = watched {
            watcher.spawn(self.clone().watch_config(path));
        }
        let shutdown = async {
            shutdown.await;
            watcher.abort_all();
        };
        self.server.serve(listener, shutdown).await.map_err(GateError::new)
    }

    /// Polls the config file, reloading when a modification is seen. Polling
    /// (rather than file system events) is reliable across Docker bind
    /// mounts. A failed reload is logged and the previous config keeps
    /// serving.
    async fn watch_config(self: Arc<Self>, path: PathBuf) {
        let interval = match u64::try_from(self.static_cfg.server.reload_interval_seconds) {
            Ok(n) if n > 0 => Duration::from_secs(n),
            _ => Duration::from_secs(2),
        };
        let mut last = self.config_stamp.clone();
        tracing::info!(path = %path.display(), interval = %format_duration(interval), "watching config for changes");
        loop {
            sleep(interval).await;
            // Taken before the reload reads the file, so that an edit made
            // meanwhile triggers another one.
            let stamp = Stamp::of(&path).await;
            if stamp == last {
                continue;
            }
            last = stamp;
            let result = timeout(RELOAD_TIMEOUT, self.reload())
                .await
                .unwrap_or_else(|_| Err(GateError::new("reload: context deadline exceeded")));
            if let Err(err) = result {
                tracing::error!(err = %err, "hot reload failed; keeping previous config");
            }
        }
    }

    /// Closes the open WebSocket (subscription) connections, waiting up to 5
    /// seconds for them to finish, then releases the database pool.
    pub async fn close(&self) {
        self.server.shutdown(SHUTDOWN_GRACE).await;
        self.db.close().await;
    }
}

/// Builds one serving generation (hooks, catalog, per-role schemas,
/// verifier) on the existing pool.
async fn build_generation(db: &Db, registry: &Registry, cfg: Arc<Config>) -> Result<Generation, GateError> {
    let hooks = build_hooks(&cfg, registry)?;
    // Views are exposed only when the config names them (a role rule, a
    // tables: entry, a relationship target or the include list).
    let options = gqlgate_catalog::Options {
        include: cfg.schema_gen.tables.include.clone(),
        exclude: cfg.schema_gen.tables.exclude.clone(),
        views: cfg.named_tables(),
    };
    let catalog = Arc::new(load_with(db, &cfg.database.schema, &options).await.map_err(GateError::new)?);
    let built = gqlgate_schema::build(gqlgate_schema::Options {
        db: Some(db.clone()),
        catalog: catalog.clone(),
        config: cfg.clone(),
        hooks: Arc::new(hooks),
    })
    .await
    .map_err(GateError::new)?;
    let roles = built.schemas.len();

    // Where a caller's role comes from: a resolver registered by a hooks/
    // file wins, then jwt.role_lookup (the database), else the verifier reads
    // jwt.role_claim.
    let lookup = &cfg.jwt.role_lookup;
    let resolver: Option<Arc<dyn RoleResolver>> = match &registry.role_resolver {
        Some(custom) => Some(custom.clone()),
        None if lookup.enabled() => {
            let integer_id = validate_role_lookup(db, lookup).await?;
            Some(Arc::new(DbRoleResolver::new(db.clone(), lookup, integer_id)))
        }
        None => None,
    };
    let mut verifier = Verifier::new(&cfg.jwt, cfg.roles.keys(), resolver).map_err(GateError::new)?;
    // Roles a caller may switch to with the role header, from the identity
    // database (a claim-based list is set up by the verifier itself).
    if cfg.jwt.allowed_roles_from_db() {
        let integer_id = validate_allowed_roles(db, lookup).await?;
        verifier.set_allowed_roles(Arc::new(DbAllowedRoles::new(db.clone(), lookup, integer_id)));
    }
    let state = Arc::new(State::new(cfg.clone(), built, Arc::new(verifier)));
    Ok(Generation { cfg, catalog, state, roles })
}

/// Rejects config changes that cannot be applied without a restart (they
/// would need a new pool or a new listener).
fn reload_compatible(old: &Config, next: &Config) -> Result<(), GateError> {
    let (db, next_db) = (&old.database, &next.database);
    if db.dsn() != next_db.dsn() {
        bail!("reload rejected: database connection/schema changed — restart required");
    }
    // The pool is sized once. Accepting a new size without applying it would
    // also let server.max_parallel_root_fields be validated against a pool
    // larger than the one actually in use.
    if (db.max_open_conns, db.max_idle_conns) != (next_db.max_open_conns, next_db.max_idle_conns) {
        bail!("reload rejected: database.max_open_conns/max_idle_conns changed — restart required");
    }
    let (server, next_server) = (&old.server, &next.server);
    if (&server.host, server.port, &server.path) != (&next_server.host, next_server.port, &next_server.path) {
        bail!("reload rejected: server host/port/path changed — restart required");
    }
    // The listener counts its connections against the limit it started with.
    if server.max_connections != next_server.max_connections {
        bail!("reload rejected: server.max_connections changed — restart required");
    }
    Ok(())
}

/// Identifies a version of the config file: modification time and size, or
/// None while there is no such file.
#[derive(Clone, Debug, Default, PartialEq)]
struct Stamp(Option<(Option<SystemTime>, u64)>);

impl Stamp {
    async fn of(path: &Path) -> Self {
        Self(tokio::fs::metadata(path).await.ok().map(|m| (m.modified().ok(), m.len())))
    }
}

/// Logs one warning per setting that is meant for development only, so that
/// a production deployment that kept one says so in its first log lines.
fn warn_development_settings(cfg: &Config) {
    for setting in development_settings(cfg) {
        tracing::warn!("development setting on: {setting}");
    }
}

fn development_settings(cfg: &Config) -> Vec<&'static str> {
    let server = &cfg.server;
    let any_origin = server.cors.enabled && server.cors.allowed_origins.iter().any(|o| o == "*");
    // Db::open has parsed the same options already, so they parse here.
    let plain_remote_db =
        DbOptions::try_from(&cfg.database).is_ok_and(|db| db.tls == TlsMode::Off && !is_loopback(&db.host));
    [
        (server.graphiql, "server.graphiql (GET serves the GraphiQL IDE)"),
        (server.debug, "server.debug (SQL statements are logged with their arguments, which are user data)"),
        (server.expose_db_errors, "server.expose_db_errors (clients see the database's own error messages)"),
        (server.hot_reload, "server.hot_reload (edits of the config file take effect while serving)"),
        (any_origin, "server.cors.allowed_origins \"*\" (any web site may call the API from a browser)"),
        (cfg.jwt.allow_insecure_secret, "jwt.allow_insecure_secret (the token secret may be a published placeholder)"),
        (plain_remote_db, "database TLS off for a remote host (add tls=true to database.params)"),
    ]
    .into_iter()
    .filter_map(|(on, setting)| on.then_some(setting))
    .collect()
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn join_host_port(host: &str, port: i64) -> String {
    if host.contains([':', '%']) { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// The one-call entry point: loads the config, sets up logging, opens the
/// gate (retrying while the database or its schema come up, for
/// `database.startup_wait_seconds`), then serves until `shutdown` completes.
/// `server.hot_reload` watches the config file.
pub async fn run(
    config_path: &Path,
    registry: Registry,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), GateError> {
    // Taken first: an edit during a long startup is then picked up as soon as
    // the watcher runs.
    let stamp = Stamp::of(config_path).await;
    let cfg = Config::load(config_path).map_err(GateError::new)?;
    crate::init_logging(cfg.server.debug);

    let mut shutdown = pin!(shutdown);
    let opts = GateOptions { config_path: Some(config_path.to_owned()), registry };
    let gate = open_with_retry(Arc::new(cfg), opts, stamp, shutdown.as_mut()).await?;
    let result = gate.listen_and_serve(shutdown).await;
    gate.close().await;
    result
}

/// Opens the gate, retrying on "not ready yet" errors (database down, or its
/// schema not yet populated by a seeder) until the startup-wait window
/// elapses. Real errors (a bad config, a genuinely empty schema after the
/// window) are returned. This lets the gateway start before its database,
/// with no external health check plumbing.
async fn open_with_retry<S: Future<Output = ()>>(
    cfg: Arc<Config>,
    opts: GateOptions,
    stamp: Stamp,
    mut shutdown: Pin<&mut S>,
) -> Result<Arc<Gate>, GateError> {
    let wait = startup_wait(std::env::var("GQLGATE_WAIT_DB").ok().as_deref(), cfg.database.startup_wait_seconds);
    let started = Instant::now();
    let mut attempt = 1;
    loop {
        let err = tokio::select! {
            gate = Gate::open_stamped(cfg.clone(), opts.clone(), stamp.clone()) => match gate {
                Ok(gate) => return Ok(gate),
                Err(err) => err,
            },
            () = shutdown.as_mut() => return Err(GateError::canceled()),
        };
        if !err.is_not_ready() || started.elapsed() >= wait {
            return Err(err);
        }
        tracing::warn!("database/schema not ready (attempt {attempt}), retrying in 2s: {err}");
        tokio::select! {
            () = sleep(RETRY_DELAY) => {}
            () = shutdown.as_mut() => return Err(GateError::canceled()),
        }
        attempt += 1;
    }
}

/// The retry window: `GQLGATE_WAIT_DB` (seconds) overrides
/// `database.startup_wait_seconds`.
fn startup_wait(env: Option<&str>, configured: i64) -> Duration {
    let seconds = env.and_then(|v| v.parse::<u64>().ok()).unwrap_or(configured.max(0).unsigned_abs());
    Duration::from_secs(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let mut c = Config::default();
        c.database.host = "h".into();
        c.database.port = 4000;
        c.database.user = "root".into();
        c.database.schema = "appdb".into();
        c.server.host = "0.0.0.0".into();
        c.server.port = 8080;
        c.server.path = "/graphql".into();
        c
    }

    #[test]
    fn reload_compatibility() {
        type Case = (&'static str, fn(&mut Config), Option<&'static str>);
        let cases: [Case; 10] = [
            ("identical", |_| (), None),
            ("a soft change", |c| c.server.debug = true, None),
            ("the database port", |c| c.database.port = 4001, Some("database connection/schema changed")),
            ("the schema", |c| c.database.schema = "other".into(), Some("database connection/schema changed")),
            // The pool is sized at open: a larger max_open_conns would
            // otherwise pass the max_parallel_root_fields check while the
            // real pool stays smaller.
            (
                "the pool size",
                |c| {
                    c.database.max_open_conns = 40;
                    c.server.max_parallel_root_fields = 20;
                },
                Some("database.max_open_conns/max_idle_conns changed"),
            ),
            (
                "the idle pool size",
                |c| c.database.max_idle_conns = 7,
                Some("database.max_open_conns/max_idle_conns changed"),
            ),
            ("the listen port", |c| c.server.port = 9090, Some("server host/port/path changed")),
            ("the listen host", |c| c.server.host = "::".into(), Some("server host/port/path changed")),
            ("the path", |c| c.server.path = "/api".into(), Some("server host/port/path changed")),
            ("the connection limit", |c| c.server.max_connections = 5, Some("server.max_connections changed")),
        ];
        for (name, change, want) in cases {
            let mut next = config();
            change(&mut next);
            let got = reload_compatible(&config(), &next).err().map(|e| e.to_string());
            assert_eq!(got, want.map(|w| format!("reload rejected: {w} — restart required")), "{name}");
        }
    }

    #[test]
    fn startup_wait_window() {
        for (env, configured, want) in [
            (None, 60, 60),
            (Some(""), 60, 60),
            (Some("90"), 60, 90),
            (Some("0"), 60, 0),
            (Some("-1"), 60, 60),
            (Some("soon"), 60, 60),
            (None, -5, 0),
        ] {
            assert_eq!(startup_wait(env, configured), Duration::from_secs(want), "{env:?} {configured}");
        }
    }

    #[test]
    fn not_ready_errors_are_retried() {
        for (message, want) in [
            ("cannot reach database at h:4000: dial tcp h:4000: connect: connection refused", true),
            ("schema \"appdb\" contains no exposable base tables (check database.schema)", true),
            ("cannot reach database at h:4000: Error 1049 (42000): Unknown database 'appdb'", true),
            ("jwt.role_lookup: identity table appdb.users does not exist", true),
            (r#"tables.b: "b" is not among the exposed tables/views of schema "appdb""#, true),
            (r#"tables.a.relationships.r: target "b" is not among the exposed tables/views"#, true),
            (
                r#"role "r" grants permissions on table "b", which is not among the exposed tables of schema "appdb""#,
                true,
            ),
            ("jwt.role_lookup: table appdb.users has no column \"role\"", false),
            ("jwt.public_key_file: no PEM block found in key.pem", false),
        ] {
            assert_eq!(GateError::new(message).is_not_ready(), want, "{message}");
        }
    }

    #[test]
    fn development_settings_are_named() {
        let mut c = config();
        c.database.host = "127.0.0.1".into();
        assert!(development_settings(&c).is_empty());
        c.server.graphiql = true;
        c.server.debug = true;
        c.server.expose_db_errors = true;
        c.server.hot_reload = true;
        c.server.cors.enabled = true;
        c.server.cors.allowed_origins = vec!["https://app.test".into(), "*".into()];
        c.jwt.allow_insecure_secret = true;
        c.database.host = "tidb.internal".into();
        let named: Vec<&str> = development_settings(&c).iter().map(|s| s.split(' ').next().unwrap()).collect();
        assert_eq!(
            named,
            [
                "server.graphiql",
                "server.debug",
                "server.expose_db_errors",
                "server.hot_reload",
                "server.cors.allowed_origins",
                "jwt.allow_insecure_secret",
                "database"
            ]
        );
        // TLS, or a database on this machine, is not worth a warning.
        let mut c = config();
        c.database.params = "tls=true".into();
        assert!(development_settings(&c).is_empty());
        for host in ["localhost", "::1", "127.0.0.2"] {
            c.database = gqlgate_config::Database { host: host.into(), ..config().database };
            assert!(development_settings(&c).is_empty(), "{host}");
        }
    }

    #[test]
    fn listen_addresses() {
        assert_eq!(join_host_port("0.0.0.0", 8080), "0.0.0.0:8080");
        assert_eq!(join_host_port("::1", 80), "[::1]:80");
    }

    #[tokio::test]
    async fn stamps_follow_the_file() {
        let path = std::env::temp_dir().join(format!("gqlgate-stamp-{}", std::process::id()));
        _ = std::fs::remove_file(&path);
        assert_eq!(Stamp::of(&path).await, Stamp::default());
        std::fs::write(&path, "a").unwrap();
        let first = Stamp::of(&path).await;
        assert_ne!(first, Stamp::default());
        assert_eq!(first, Stamp::of(&path).await);
        std::fs::write(&path, "ab").unwrap();
        assert_ne!(first, Stamp::of(&path).await);
        std::fs::remove_file(&path).unwrap();
    }
}
