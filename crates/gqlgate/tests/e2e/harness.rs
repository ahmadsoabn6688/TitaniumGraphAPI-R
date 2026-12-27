//! The test harness: one isolated gateway per test.
//!
//! ```ignore
//! #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
//! async fn test_something() {
//!     let Some(env) = Env::new(Setup::default().sql(["CREATE TABLE t (id BIGINT PRIMARY KEY)"])).await else { return };
//!     let admin = env.token("admin", 4);
//!     let r = env.must_gql(&admin, "{ posts_aggregate { count } }", json!(null)).await;
//!     assert_eq!(r.int("posts_aggregate.count"), 4);
//!     env.gql("", "{ nope }", json!(null)).await.must_fail("nope");
//! }
//! ```
//!
//! Isolation: every [`Env::new`] creates its own database named
//! gqlgate_e2e_<unix>_<rand>_<test>, loads the fixtures into it, and drops it
//! when the Env is dropped (also when the test panics). The harness never
//! creates, alters or drops any database without that prefix, and fixture SQL
//! may not switch or (re)create databases.
//!
//! Assertion helpers shared by the test files (`want_ids`, `want_int`,
//! `want_code`, ...) are in `helpers.rs`, the WebSocket client is in
//! `wsclient.rs`.

// Not every helper is used by the tests at any one time.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::SocketAddr;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gqlgate::{Gate, GateOptions, Registry};
use gqlgate_config::Config;
use gqlgate_db::{Db, DbOptions, ExecResult};
use gqlgate_graphql::{Map, Value};
use serde_json::{Value as Json, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// The environment variable holding the go-sql-driver DSN of the TiDB server
/// to test against (no database name needed; any given is ignored).
pub const ENV_DSN: &str = "GQLGATE_E2E_DSN";

/// Prefixes every database the harness creates. Nothing else is ever created
/// or dropped.
pub const DB_PREFIX: &str = "gqlgate_e2e_";

/// The HS256 secret of every harness gateway.
pub const JWT_SECRET: &str = "gqlgate-e2e-secret-0123456789abcdef0123456789";

/// How old a leftover gqlgate_e2e_* database (from a crashed or killed run)
/// must be before a later run sweeps it.
const STALE_AFTER: Duration = Duration::from_secs(6 * 3600);

/// How many tests may have an Env at once, so that a small TiDB is not
/// overloaded.
const MAX_LIVE: usize = 6;

/// The default fixture: the demo blog schema (users, posts, comments,
/// documents, audit_log) with FKs, a JSON column, a VECTOR column and UNIQUE
/// username/email columns. See testdata/blog.sql for the rows.
pub const BLOG_FIXTURE: &str = include_str!("testdata/blog.sql");

/// Mirrors the roles of the demo gqlgate.yaml (admin, author, anonymous).
/// Override it per test with [`Setup::roles_yaml`].
pub const DEFAULT_ROLES_YAML: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
      users:
        select:
          allow: true
          columns: [id, username, role, name, email, is_active, balance, metadata, created_at]
        insert: true
        update: true
        delete: true

  author:
    tables:
      users:
        select:
          allow: true
          columns: [id, name, is_active, created_at]
      posts:
        select: true
        insert:
          allow: true
          columns: [title, body, published, published_on]
          presets:
            author_id: ":jwt.sub"
        update:
          allow: true
          columns: [title, body, published, published_on]
          filter: "author_id = :jwt.sub"
        delete:
          allow: true
          filter: "author_id = :jwt.sub"
      comments:
        select: true
        insert:
          allow: true
          columns: [post_id, body]
          presets:
            user_id: ":jwt.sub"
          # every inserted comment must be on a post the author can see
          check: "post_id IN (SELECT id FROM posts WHERE published = 1 OR author_id = :jwt.sub)"
        delete:
          allow: true
          filter: "user_id = :jwt.sub OR post_id IN (SELECT id FROM posts WHERE author_id = :jwt.sub)"

  anonymous:
    tables:
      posts:
        select:
          allow: true
          columns: [id, author_id, title, body, published_on, created_at]
          filter: "published = 1"
          # Public clients get an index-friendly filter surface: no
          # regex / LIKE scans, and body is readable but not filterable.
          filterable_columns:
            id: all
            author_id: all
            title: [_eq, _in, _starts_with, _istarts_with, _icontains]
            published_on: all
            created_at: all
      users:
        select:
          allow: true
          columns: [id, name]
      comments:
        select: true
      documents:
        select: true
"#;

/// The YAML the harness renders into the gateway config. Placeholders:
/// {{.Host}} {{.Port}} {{.User}} {{.Password}} {{.Schema}} {{.Secret}} (all
/// already YAML-quoted where needed), {{.Debug}}, {{.Extra}} and {{.Roles}}
/// (raw YAML blocks appended at the top level). The role comes from the `role`
/// claim, so [`Env::token`] can mint a token for any user/role pair.
pub const DEFAULT_CONFIG_TEMPLATE: &str = r#"version: 1
database:
  host: {{.Host}}
  port: {{.Port}}
  user: {{.User}}
  password: {{.Password}}
  schema: {{.Schema}}
  max_open_conns: 10
server:
  path: /graphql
  graphiql: false
  debug: {{.Debug}}
jwt:
  algorithm: HS256
  secret: {{.Secret}}
  role_claim: role
  anonymous_role: anonymous
  leeway_seconds: 5
schema_gen:
  default_page_size: 25
  max_page_size: 200
{{.Extra}}
{{.Roles}}
"#;

type Mutation = Box<dyn FnOnce(&mut Config) + Send>;

/// What [`Env::new`] builds. Start from `Setup::default()`.
pub struct Setup {
    fixtures: Vec<String>,
    extra_sql: Vec<String>,
    template: String,
    roles: String,
    extra: String,
    debug: bool,
    mutate: Vec<Mutation>,
    registry: Registry,
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            fixtures: vec![BLOG_FIXTURE.to_owned()],
            extra_sql: Vec::new(),
            template: DEFAULT_CONFIG_TEMPLATE.to_owned(),
            roles: DEFAULT_ROLES_YAML.to_owned(),
            extra: String::new(),
            debug: false,
            mutate: Vec::new(),
            registry: Registry::default(),
        }
    }
}

impl Setup {
    /// Replaces the default fixture ([`BLOG_FIXTURE`]) with the given SQL
    /// scripts, loaded in order.
    pub fn fixtures<S: Into<String>>(mut self, scripts: impl IntoIterator<Item = S>) -> Self {
        self.fixtures = scripts.into_iter().map(Into::into).collect();
        self
    }

    /// Runs extra statements after the fixtures (e.g. a test-specific table or
    /// view). Each string is one statement or a ;-separated script. Adds up.
    pub fn sql<S: Into<String>>(mut self, statements: impl IntoIterator<Item = S>) -> Self {
        self.extra_sql.extend(statements.into_iter().map(Into::into));
        self
    }

    /// Replaces [`DEFAULT_ROLES_YAML`]. It must be a complete top-level
    /// `roles:` block.
    pub fn roles_yaml(mut self, roles: impl Into<String>) -> Self {
        self.roles = roles.into();
        self
    }

    /// Appends raw top-level YAML (e.g. a `hooks:` block) to the rendered
    /// config.
    pub fn extra_yaml(mut self, extra: impl Into<String>) -> Self {
        self.extra = extra.into();
        self
    }

    /// Replaces [`DEFAULT_CONFIG_TEMPLATE`] entirely (same placeholders).
    pub fn config_template(mut self, template: impl Into<String>) -> Self {
        self.template = template.into();
        self
    }

    /// Turns on server.debug (SQL logging, unmasked DB errors).
    pub fn debug(mut self) -> Self {
        self.debug = true;
        self
    }

    /// Mutates the parsed config before the gateway opens. Mutations are not
    /// persisted to the config file, so [`Env::reload`] does not replay them.
    pub fn config(mut self, f: impl FnOnce(&mut Config) + Send + 'static) -> Self {
        self.mutate.push(Box::new(f));
        self
    }

    /// Registers hooks, custom fields, object fields and role resolvers.
    pub fn registry(mut self, f: impl FnOnce(&mut Registry)) -> Self {
        f(&mut self.registry);
        self
    }
}

/// One isolated gateway: a private database, the gateway opened over it, and
/// a server on a local port.
pub struct Env {
    /// The private gqlgate_e2e_* database.
    pub db_name: String,
    /// A direct connection to `db_name` for test setup and verification (it
    /// bypasses gqlgate and its RBAC entirely).
    pub db: Db,
    /// The in-process gateway.
    pub gate: Arc<Gate>,
    /// The config the gateway was opened with.
    pub config: Config,
    /// The YAML file the config was loaded from (what a reload reads).
    pub config_path: PathBuf,
    /// Where the gateway listens.
    pub addr: SocketAddr,
    /// The template a reload renders; see [`Setup::config_template`].
    pub template: String,
    fields: BTreeMap<&'static str, String>,
    _cleanup: Cleanup,
}

impl Env {
    /// Creates an isolated gateway for the running test, or returns None when
    /// GQLGATE_E2E_DSN is not set. Everything it creates goes away with it.
    ///
    /// Call it from the test's own task (not a spawned one), and one after
    /// another when a test needs several: they share the test's slot among
    /// the [`MAX_LIVE`].
    pub async fn new(setup: Setup) -> Option<Env> {
        let Ok(dsn) = std::env::var(ENV_DSN) else {
            eprintln!("{ENV_DSN} not set; skipping end-to-end test");
            return None;
        };
        let slot = live_slot().await;
        let mut base = DbOptions::from_dsn(&dsn).unwrap_or_else(|e| panic!("{ENV_DSN}: {e}"));
        base.schema = String::new();
        base.max_open_conns = 2;
        base.connect_timeout = Some(Duration::from_secs(15));

        let admin = Db::open_with(base.clone());
        admin
            .ping()
            .await
            .unwrap_or_else(|e| panic!("cannot reach TiDB at {}:{} ({ENV_DSN}): {e}", base.host, base.port));
        static SWEEP: OnceCell<()> = OnceCell::const_new();
        SWEEP.get_or_init(|| sweep_stale(&admin)).await;

        let thread = std::thread::current();
        let name = new_db_name(thread.name().filter(|n| *n != "main").unwrap_or_default());
        admin
            .exec(&format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4"), &[])
            .await
            .unwrap_or_else(|e| panic!("create database {name}: {e}"));
        let mut cleanup = Cleanup {
            runtime: tokio::runtime::Handle::current(),
            name: name.clone(),
            admin,
            db: None,
            gate: None,
            server: None,
            dir: None,
            _slot: slot,
        };

        let mut options = base.clone();
        options.schema.clone_from(&name);
        // The scripts share one connection.
        let loader = Db::open_with(DbOptions { max_open_conns: 1, max_idle_conns: 1, ..options.clone() });
        for (i, script) in setup.fixtures.iter().enumerate() {
            if let Err(e) = exec_script(&loader, script).await {
                panic!("load fixture {} into {name}: {e}", i + 1);
            }
        }
        for script in &setup.extra_sql {
            if let Err(e) = exec_script(&loader, script).await {
                panic!("extra SQL into {name}: {e}");
            }
        }
        loader.close().await;
        options.max_open_conns = 4;
        let db = Db::open_with(options);
        cleanup.db = Some(db.clone());

        let fields = BTreeMap::from([
            ("Host", yaml_quote(&base.host)),
            ("Port", base.port.to_string()),
            ("User", yaml_quote(&base.user)),
            ("Password", yaml_quote(&base.password)),
            ("Schema", yaml_quote(&name)),
            ("Secret", yaml_quote(JWT_SECRET)),
            ("Debug", setup.debug.to_string()),
            ("Extra", setup.extra),
            ("Roles", setup.roles),
        ]);
        let dir = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        let config_path = dir.join("gqlgate.yaml");
        cleanup.dir = Some(dir);
        write_config(&config_path, &setup.template, &fields);
        let mut config = Config::load(&config_path).unwrap_or_else(|e| panic!("load harness config: {e}"));
        // GQLGATE_DB_* environment overrides take priority over the file;
        // refuse to run if they would point the gateway anywhere but the
        // private database.
        let d = &config.database;
        if d.schema != name || d.host != base.host || d.port != i64::from(base.port) {
            panic!(
                "config resolved to {}:{}/{} instead of {}:{}/{name}: unset GQLGATE_DB_* variables when running e2e tests",
                d.host, d.port, d.schema, base.host, base.port
            );
        }
        for f in setup.mutate {
            f(&mut config);
        }

        let gate_options = GateOptions { config_path: Some(config_path.clone()), registry: setup.registry };
        let gate = match timeout(Duration::from_secs(120), Gate::open(config.clone(), gate_options)).await {
            Ok(Ok(gate)) => gate,
            Ok(Err(e)) => panic!("Gate::open: {e}"),
            Err(_) => panic!("Gate::open did not finish within 2 minutes"),
        };
        cleanup.gate = Some(gate.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a local port");
        let addr = listener.local_addr().expect("local address");
        let (stop, stopped) = oneshot::channel::<()>();
        let serving = gate.clone();
        let task = tokio::spawn(async move {
            let shutdown = async move {
                let _ = stopped.await;
            };
            serving.serve(listener, shutdown).await.map_err(|e| e.to_string())
        });
        cleanup.server = Some((stop, task));

        Some(Env {
            db_name: name,
            db,
            gate,
            config,
            config_path,
            addr,
            template: setup.template,
            fields,
            _cleanup: cleanup,
        })
    }

    /// The GraphQL endpoint.
    pub fn url(&self) -> String {
        format!("http://{}{}", self.addr, self.config.server.path)
    }

    /// Mints a valid HS256 token carrying {"role": role, "sub": sub}.
    #[track_caller]
    pub fn token(&self, role: &str, sub: impl Into<Json>) -> String {
        self.token_with(role, sub, json!({}))
    }

    /// Like [`Env::token`], plus the claims of the object `extra` (they win).
    #[track_caller]
    pub fn token_with(&self, role: &str, sub: impl Into<Json>, extra: Json) -> String {
        let mut claims = json!({"role": role, "sub": sub.into()});
        let Json::Object(extra) = extra else { panic!("extra claims must be an object, got {extra}") };
        for (k, v) in extra {
            claims[k] = v;
        }
        self.sign_claims(claims)
    }

    /// Mints a token from exactly the given claims (iat/exp are added when
    /// absent), via the gateway's own `Gate::sign_token`.
    #[track_caller]
    pub fn sign_claims(&self, claims: Json) -> String {
        self.gate.sign_token(to_map(&claims)).unwrap_or_else(|e| panic!("sign token: {e}"))
    }

    /// Rewrites the config file with a new roles block (the rest of the
    /// rendered config is unchanged) and hot-reloads the gateway, returning
    /// the reload's error text so tests can assert on rejected reloads.
    pub async fn reload(&mut self, roles_yaml: &str) -> Result<(), String> {
        self.fields.insert("Roles", roles_yaml.to_owned());
        self.write_and_reload().await
    }

    /// Like [`Env::reload`], with a new extra top-level YAML block (see
    /// [`Setup::extra_yaml`]; e.g. a tables: section).
    pub async fn reload_extra(&mut self, extra: &str) -> Result<(), String> {
        self.fields.insert("Extra", extra.to_owned());
        self.write_and_reload().await
    }

    async fn write_and_reload(&self) -> Result<(), String> {
        write_config(&self.config_path, &self.template, &self.fields);
        match timeout(Duration::from_secs(60), self.gate.reload()).await {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err("reload did not finish within a minute".to_owned()),
        }
    }

    /// Runs one statement directly against the private database.
    #[track_caller]
    pub fn exec<'a>(&'a self, sql: &'a str, args: &'a [Value]) -> impl Future<Output = ExecResult> + Send + 'a {
        let at = Location::caller();
        async move { self.db.exec(sql, args).await.unwrap_or_else(|e| panic!("exec {sql:?}: {e} (called at {at})")) }
    }

    /// The only value of a single-row query directly against the private
    /// database.
    #[track_caller]
    pub fn query_value<'a>(&'a self, sql: &'a str, args: &'a [Value]) -> impl Future<Output = Value> + Send + 'a {
        let at = Location::caller();
        async move {
            let rows = self.db.query(sql, args).await.unwrap_or_else(|e| panic!("query {sql:?}: {e} (called at {at})"));
            match rows.rows.into_iter().next().and_then(|r| r.into_iter().next()) {
                Some(v) => v,
                None => panic!("query {sql:?}: no rows (called at {at})"),
            }
        }
    }

    /// Runs a single-value query directly against the private database; NULL
    /// is 0.
    #[track_caller]
    pub fn query_int<'a>(&'a self, sql: &'a str, args: &'a [Value]) -> impl Future<Output = i64> + Send + 'a {
        let at = Location::caller();
        let value = self.query_value(sql, args);
        async move {
            match value.await {
                Value::Null => 0,
                Value::Int(n) => n,
                Value::Bool(b) => i64::from(b),
                // DECIMAL, e.g. a SUM of integers
                Value::Str(s) if s.parse::<i64>().is_ok() => s.parse().unwrap_or_default(),
                v => panic!("query {sql:?}: not an integer: {v:?} (called at {at})"),
            }
        }
    }

    /// Runs a single-value query directly against the private database; NULL
    /// is "".
    #[track_caller]
    pub fn query_string<'a>(&'a self, sql: &'a str, args: &'a [Value]) -> impl Future<Output = String> + Send + 'a {
        let value = self.query_value(sql, args);
        async move {
            match value.await {
                Value::Null => String::new(),
                Value::Str(s) => s.to_string(),
                Value::Bytes(b) => String::from_utf8_lossy(&b).into_owned(),
                Value::DateTime(t) => t.to_string(),
                Value::Date(d) => d.to_string(),
                v => format!("{v:?}"),
            }
        }
    }

    /// Posts a query as the bearer of `token` ("" = no Authorization header,
    /// i.e. the anonymous role) and returns the decoded response. It panics
    /// only on transport/decoding problems; GraphQL errors are returned.
    ///
    /// The future borrows nothing, so requests can be spawned or joined.
    #[track_caller]
    pub fn gql(&self, token: &str, query: &str, vars: Json) -> impl Future<Output = GqlResult> + Send + use<> {
        let authorization = format!("Bearer {token}");
        let headers = [("Authorization", authorization.as_str())];
        self.do_(if token.is_empty() { &[] } else { &headers }, query, vars)
    }

    /// Posts a query with arbitrary request headers.
    #[track_caller]
    pub fn do_(
        &self,
        headers: &[(&str, &str)],
        query: &str,
        vars: Json,
    ) -> impl Future<Output = GqlResult> + Send + use<> {
        let at = Location::caller();
        let body = json!({"query": query, "variables": vars}).to_string();
        let headers: Vec<_> = [("Content-Type", "application/json")].iter().chain(headers).copied().collect();
        let response = self.http("POST", &self.config.server.path, &headers, &body);
        async move {
            let r = response.await;
            GqlResult::decode(r.status, r.headers, r.body).unwrap_or_else(|e| panic!("{e} (called at {at})"))
        }
    }

    /// [`Env::gql`] that fails the test on any GraphQL error or non-200
    /// status.
    #[track_caller]
    pub fn must_gql(&self, token: &str, query: &str, vars: Json) -> impl Future<Output = GqlResult> + Send + use<> {
        let at = Location::caller();
        let result = self.gql(token, query, vars);
        async move {
            let r = result.await;
            if !r.is_ok() {
                panic!("expected success, got HTTP {}: {} (called at {at})", r.status, r.raw);
            }
            r
        }
    }

    /// One plain HTTP request to the gateway.
    #[track_caller]
    pub fn http(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> impl Future<Output = HttpResponse> + Send + use<> {
        let at = Location::caller();
        let addr = self.addr;
        let what = format!("{method} http://{addr}{path}");
        let mut request = request_head(method, path, addr, headers);
        let _ = write!(request, "Connection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        async move {
            let exchange = async {
                let mut stream = TcpStream::connect(addr).await?;
                stream.set_nodelay(true)?;
                stream.write_all(request.as_bytes()).await?;
                let (response, rest) = read_head(&mut stream).await?;
                read_body(&mut stream, response, rest).await
            };
            match timeout(Duration::from_secs(120), exchange).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => panic!("{what}: {e} (called at {at})"),
                Err(_) => panic!("{what}: no response within 2 minutes (called at {at})"),
            }
        }
    }
}

/// Opens another gateway, e.g. to assert that a bad config is refused.
pub async fn open_gate(config: &Config, registry: Registry) -> Result<Arc<Gate>, String> {
    let options = GateOptions { config_path: None, registry };
    match timeout(Duration::from_secs(60), Gate::open(config.clone(), options)).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("Gate::open did not finish within a minute".to_owned()),
    }
}

/// One entry of a GraphQL response's errors array.
#[derive(Clone, Debug, Default)]
pub struct GqlErr {
    pub message: String,
    pub path: Vec<Json>,
    /// Null when absent.
    pub extensions: Json,
    /// Null when absent.
    pub locations: Json,
}

impl GqlErr {
    /// extensions.code, or "".
    pub fn code(&self) -> &str {
        self.extensions["code"].as_str().unwrap_or_default()
    }

    pub fn decode_list(errors: &Json) -> Result<Vec<GqlErr>, String> {
        let list = match errors {
            Json::Null => return Ok(Vec::new()),
            Json::Array(l) => l,
            v => return Err(format!("errors is not a list: {v}")),
        };
        let decode = |e: &Json| {
            let message = e["message"].as_str().ok_or_else(|| format!("an error without a message: {e}"))?;
            Ok(GqlErr {
                message: message.to_owned(),
                path: e["path"].as_array().cloned().unwrap_or_default(),
                extensions: e["extensions"].clone(),
                locations: e["locations"].clone(),
            })
        };
        list.iter().map(decode).collect()
    }
}

/// A decoded GraphQL response.
#[derive(Clone, Debug, Default)]
pub struct GqlResult {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    /// The body as received.
    pub raw: String,
    /// Null when absent.
    pub data: Json,
    pub errors: Vec<GqlErr>,
}

static NULL: Json = Json::Null;

impl GqlResult {
    pub fn decode(status: u16, headers: Vec<(String, String)>, raw: String) -> Result<GqlResult, String> {
        let body: Json =
            serde_json::from_str(&raw).map_err(|e| format!("decode response (HTTP {status}): {e}\n{raw}"))?;
        let errors =
            GqlErr::decode_list(&body["errors"]).map_err(|e| format!("decode response (HTTP {status}): {e}\n{raw}"))?;
        Ok(GqlResult { status, headers, data: body["data"].clone(), errors, raw })
    }

    /// HTTP 200 without errors.
    pub fn is_ok(&self) -> bool {
        self.status == 200 && self.errors.is_empty()
    }

    /// Fails the test unless the response is HTTP 200 with no errors.
    #[track_caller]
    pub fn must_ok(self) -> Self {
        assert!(self.is_ok(), "expected success, got HTTP {}: {}", self.status, self.raw);
        self
    }

    /// Fails the test unless the response carries an error whose message
    /// contains `substr` (any error when it is "").
    #[track_caller]
    pub fn must_fail(self, substr: &str) -> Self {
        let (status, raw) = (self.status, &self.raw);
        assert!(!self.errors.is_empty(), "expected an error containing {substr:?}, got HTTP {status}: {raw}");
        assert!(self.errors.iter().any(|e| e.message.contains(substr)), "no error contains {substr:?}: {raw}");
        self
    }

    /// Walks data by a dot path; numeric segments index lists
    /// ("posts_connection.nodes.0.id"). Missing paths yield null.
    pub fn get(&self, path: &str) -> &Json {
        let mut cur = &self.data;
        for seg in path.split('.') {
            cur = match cur {
                Json::Object(m) => m.get(seg),
                Json::Array(l) => seg.parse::<usize>().ok().and_then(|i| l.get(i)),
                _ => None,
            }
            .unwrap_or(&NULL);
        }
        cur
    }

    /// The integer at `path` (a number, or a Decimal / BigInt rendered as a
    /// string), failing the test if it is not one.
    #[track_caller]
    pub fn int(&self, path: &str) -> i64 {
        let n = match self.get(path) {
            Json::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Json::String(s) => s.parse().ok(),
            _ => None,
        };
        n.unwrap_or_else(|| panic!("{path}: not an integer in {}", self.raw))
    }

    /// The string at `path`, failing the test if it is not one.
    #[track_caller]
    pub fn string(&self, path: &str) -> &str {
        self.get(path).as_str().unwrap_or_else(|| panic!("{path}: not a string in {}", self.raw))
    }

    /// The list at `path`, failing the test if it is not one.
    #[track_caller]
    pub fn list(&self, path: &str) -> &Vec<Json> {
        self.get(path).as_array().unwrap_or_else(|| panic!("{path}: not a list in {}", self.raw))
    }

    /// The "id" field of every object in the list at `path`.
    #[track_caller]
    pub fn ids(&self, path: &str) -> Vec<i64> {
        let n = self.list(path).len();
        let mut ids = Vec::with_capacity(n);
        for i in 0..n {
            ids.push(self.int(&format!("{path}.{i}.id")));
        }
        ids
    }

    /// A response header; `name` in lower case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

// --- demo files -------------------------------------------------------------

fn repository_file(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(path);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    text.replace("\r\n", "\n")
}

/// The demo gqlgate.yaml of the repository, so the documented examples keep
/// working.
pub fn demo_config() -> Config {
    let raw = repository_file("gqlgate.yaml").replace("${GQLGATE_JWT_SECRET}", JWT_SECRET);
    Config::parse(raw).unwrap_or_else(|e| panic!("demo gqlgate.yaml: {e}"))
}

/// The part of the demo seed (example/seed.sql) that the blog fixture does not
/// have: the view, the keyless table and the comments the demo config refers
/// to.
pub fn demo_modeling_sql() -> String {
    let seed = repository_file("example/seed.sql");
    let start = seed.find("CREATE VIEW post_stats").expect("example/seed.sql has no post_stats view");
    seed[start..].to_owned()
}

// --- HTTP plumbing ----------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct HttpResponse {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    /// A response header; `name` in lower case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// The request line and headers, without the empty line that ends them.
pub fn request_head(method: &str, path: &str, addr: SocketAddr, headers: &[(&str, &str)]) -> String {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head
}

fn bad_response(what: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(format!("malformed response: {what}"))
}

/// Reads a response's status line and headers; also returns the bytes read
/// beyond them.
pub async fn read_head(stream: &mut TcpStream) -> std::io::Result<(HttpResponse, Vec<u8>)> {
    let mut buf = Vec::new();
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if stream.read_buf(&mut buf).await? == 0 {
            return Err(bad_response(format!("closed after {:?}", String::from_utf8_lossy(&buf))));
        }
    };
    let rest = buf.split_off(end + 4);
    let head = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = head.trim_end().split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| bad_response(status_line))?;
    let mut headers = Vec::new();
    for line in lines {
        let (k, v) = line.split_once(':').ok_or_else(|| bad_response(line))?;
        headers.push((k.to_ascii_lowercase(), v.trim().to_owned()));
    }
    Ok((HttpResponse { status, headers, body: String::new() }, rest))
}

pub async fn read_body(
    stream: &mut TcpStream,
    mut response: HttpResponse,
    mut buf: Vec<u8>,
) -> std::io::Result<HttpResponse> {
    let length = response.header("content-length").map(|v| v.parse::<usize>().map_err(|_| bad_response(v)));
    let chunked = response.header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    if let Some(length) = length.transpose()? {
        while buf.len() < length {
            if stream.read_buf(&mut buf).await? == 0 {
                return Err(bad_response(format!("{} of {length} body bytes", buf.len())));
            }
        }
        buf.truncate(length);
    } else {
        // The request asked for "Connection: close", so the end of the stream
        // ends the body in any case.
        stream.read_to_end(&mut buf).await?;
        if chunked {
            buf = unchunk(&buf).ok_or_else(|| bad_response("chunked encoding"))?;
        }
    }
    response.body = String::from_utf8(buf).map_err(bad_response)?;
    Ok(response)
}

pub fn unchunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = data.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&data[..eol]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        data = &data[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size..)?.strip_prefix(b"\r\n")?;
    }
}

// --- database plumbing ------------------------------------------------------

/// Waits for one of the [`MAX_LIVE`] slots. The Envs of one test (which all
/// live on its thread) share a slot: if each waited for its own, tests holding
/// one while waiting for a second could block each other for good.
async fn live_slot() -> Arc<OwnedSemaphorePermit> {
    static LIVE: std::sync::LazyLock<Arc<Semaphore>> = std::sync::LazyLock::new(|| Arc::new(Semaphore::new(MAX_LIVE)));
    thread_local! {
        static SLOT: RefCell<Weak<OwnedSemaphorePermit>> = const { RefCell::new(Weak::new()) };
    }
    if let Some(slot) = SLOT.with_borrow(Weak::upgrade) {
        return slot;
    }
    let slot = Arc::new(LIVE.clone().acquire_owned().await.expect("never closed"));
    SLOT.set(Arc::downgrade(&slot));
    slot
}

/// The task running `Gate::serve`.
type Serving = JoinHandle<Result<(), String>>;

/// Tears down what [`Env::new`] built so far, whether the test passed, failed
/// or never got its Env.
struct Cleanup {
    runtime: tokio::runtime::Handle,
    name: String,
    admin: Db,
    db: Option<Db>,
    gate: Option<Arc<Gate>>,
    server: Option<(oneshot::Sender<()>, Serving)>,
    dir: Option<PathBuf>,
    _slot: Arc<OwnedSemaphorePermit>,
}

impl Cleanup {
    /// Returns what went wrong.
    async fn run(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        let step = Duration::from_secs(60);
        let server = self.server.take().map(|(stop, task)| {
            let _ = stop.send(());
            task
        });
        if let Some(gate) = self.gate.take()
            && timeout(step, gate.close()).await.is_err()
        {
            problems.push("the gate did not close within a minute".to_owned());
        }
        if let Some(task) = server {
            match timeout(step, task).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(e))) => problems.push(format!("Gate::serve: {e}")),
                Ok(Err(e)) => problems.push(format!("Gate::serve: {e}")),
                Err(_) => problems.push("Gate::serve did not return within a minute".to_owned()),
            }
        }
        if let Some(db) = self.db.take() {
            let _ = timeout(step, db.close()).await;
        }
        if harness_db_time(&self.name).is_none() {
            problems.push(format!("refusing to drop {:?}: not a harness database", self.name));
        } else {
            let drop = format!("DROP DATABASE IF EXISTS `{}`", self.name);
            match timeout(step, self.admin.exec(&drop, &[])).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => problems.push(format!("drop database {}: {e}", self.name)),
                Err(_) => problems.push(format!("drop database {}: no answer within a minute", self.name)),
            }
        }
        let _ = timeout(step, self.admin.close()).await;
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
        problems
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        // drop cannot await, and blocking is not allowed on this thread; the
        // runtime's workers keep driving the I/O meanwhile.
        let runtime = self.runtime.clone();
        let problems = std::thread::scope(|s| {
            let work = s.spawn(|| runtime.block_on(self.run()));
            work.join().unwrap_or_else(|_| vec!["the cleanup panicked".to_owned()])
        });
        for p in &problems {
            eprintln!("e2e cleanup: {p}");
        }
        if !problems.is_empty() && !std::thread::panicking() {
            panic!("e2e cleanup failed: {}", problems.join("; "));
        }
    }
}

/// Builds gqlgate_e2e_<unix>_<6 hex>_<sanitized test name>, at most 64
/// characters (the MySQL identifier limit).
pub fn new_db_name(test_name: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    // RandomState is seeded from the system's randomness and differs per
    // instance.
    let random = RandomState::new().build_hasher().finish() & 0xff_ffff;
    let mut name = format!("{DB_PREFIX}{now}_{random:06x}");
    let clean = |c: char| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' };
    let suffix: String = test_name.chars().map(clean).collect();
    let suffix = suffix.trim_matches('_');
    if !suffix.is_empty() {
        name = name + "_" + suffix;
    }
    name.truncate(64);
    name.trim_end_matches('_').to_owned()
}

/// The creation time in a name generated by [`new_db_name`]; None for any
/// other name.
pub fn harness_db_time(name: &str) -> Option<u64> {
    let mut parts = name.strip_prefix(DB_PREFIX)?.splitn(3, '_');
    let (time, random, test) = (parts.next()?, parts.next()?, parts.next().unwrap_or_default());
    let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let word = |b: u8| b.is_ascii_digit() || b.is_ascii_lowercase() || b == b'_';
    let ok = time.len() == 10
        && time.bytes().all(|b| b.is_ascii_digit())
        && random.len() == 6
        && random.bytes().all(lower_hex)
        && test.bytes().all(word);
    ok.then(|| time.parse().ok()).flatten()
}

/// Drops harness databases left behind by runs that died before their cleanup
/// (only names matching the harness pattern, older than [`STALE_AFTER`], so
/// concurrent runs are never disturbed).
async fn sweep_stale(admin: &Db) {
    let rows = match admin
        .query(r"SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME LIKE 'gqlgate\_e2e\_%'", &[])
        .await
    {
        Ok(rows) => rows.rows,
        Err(e) => return eprintln!("e2e: listing stale databases: {e}"),
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let cutoff = now.saturating_sub(STALE_AFTER.as_secs());
    for name in rows.iter().filter_map(|r| r.first()?.as_str()) {
        if harness_db_time(name).is_some_and(|t| t < cutoff)
            && let Err(e) = admin.exec(&format!("DROP DATABASE IF EXISTS `{name}`"), &[]).await
        {
            eprintln!("e2e: dropping stale {name}: {e}");
        }
    }
}

/// Runs a ;-separated SQL script, using the same naive rules as the demo seed:
/// `--` comment lines are dropped, and semicolons inside string literals are
/// not supported. Statements that switch or (re)create databases are rejected
/// so a fixture can only ever touch the private database.
async fn exec_script(db: &Db, script: &str) -> Result<(), String> {
    for (i, stmt) in split_script(script)?.iter().enumerate() {
        db.exec(stmt, &[]).await.map_err(|e| format!("statement {} failed: {e}\n{stmt}", i + 1))?;
    }
    Ok(())
}

/// Splits and validates a script; the whole script is rejected before anything
/// runs if any statement is forbidden.
pub fn split_script(script: &str) -> Result<Vec<String>, String> {
    let lines: Vec<&str> = script.lines().filter(|l| !l.trim_start().starts_with("--")).collect();
    let mut stmts = Vec::new();
    for stmt in lines.join("\n").split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if forbidden_statement(stmt) {
            return Err(format!(
                "statement {} is not allowed in e2e fixtures (they run inside the private database):\n{stmt}",
                stmts.len() + 1
            ));
        }
        stmts.push(stmt.to_owned());
    }
    Ok(stmts)
}

/// USE, or CREATE / DROP / ALTER DATABASE.
pub fn forbidden_statement(stmt: &str) -> bool {
    fn word(s: &str) -> (&str, &str) {
        let s = s.trim_start();
        s.split_at(s.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(s.len()))
    }
    let is = |w: &str, any: &[&str]| any.iter().any(|a| w.eq_ignore_ascii_case(a));
    let (first, rest) = word(stmt);
    is(first, &["USE"]) || (is(first, &["CREATE", "DROP", "ALTER"]) && is(word(rest).0, &["DATABASE", "SCHEMA"]))
}

/// Renders the config template in one pass, so placeholders in the inserted
/// texts are left alone.
fn render(template: &str, fields: &BTreeMap<&'static str, String>) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("{{.") {
        let (name, after) = after.split_once("}}").expect("config template: unclosed placeholder");
        out += before;
        out += fields.get(name).unwrap_or_else(|| panic!("config template: no field {name:?}"));
        rest = after;
    }
    out + rest
}

#[track_caller]
fn write_config(path: &Path, template: &str, fields: &BTreeMap<&'static str, String>) {
    std::fs::write(path, render(template, fields)).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

/// A double-quoted YAML scalar (JSON strings are valid YAML).
pub fn yaml_quote(s: &str) -> String {
    Json::from(s).to_string()
}

/// A JSON value as the gateway's dynamic value.
pub fn to_value(v: &Json) -> Value {
    match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => Value::Int(i),
            (None, Some(u)) => Value::UInt(u),
            _ => Value::Float(n.as_f64().unwrap_or_default()),
        },
        Json::String(s) => Value::str(s.as_str()),
        Json::Array(l) => Value::list(l.iter().map(to_value).collect()),
        Json::Object(_) => Value::map(to_map(v)),
    }
}

/// A JSON object as the gateway's map.
#[track_caller]
pub fn to_map(v: &Json) -> Map {
    let Json::Object(m) = v else { panic!("not an object: {v}") };
    m.iter().map(|(k, v)| (k.as_str().into(), to_value(v))).collect()
}
