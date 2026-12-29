//! Opening, reloading, watching, serving and stopping a gate on a real TiDB.
//! Skipped unless `GQLGATE_E2E_DSN` is set (`root@tcp(127.0.0.1:4000)/`).

use std::fmt::Display;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gqlgate::config::{Config, Database};
use gqlgate::db::Db;
use gqlgate::graphql::{Map, Value};
use gqlgate::{Gate, GateOptions, Registry, run};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

const SECRET: &str = "gqlgate-e2e-secret-0123456789abcdef0123456789";

/// A private database and a config file pointing at it.
struct Env {
    admin: Db,
    server: Database,
    name: String,
    path: PathBuf,
}

impl Env {
    async fn new() -> Option<Env> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dsn = std::env::var("GQLGATE_E2E_DSN").ok().filter(|dsn| !dsn.is_empty())?;
        let (login, rest) = dsn.split_once("@tcp(").expect("GQLGATE_E2E_DSN");
        let (user, password) = login.split_once(':').unwrap_or((login, ""));
        let (host, port) = rest.split_once(')').and_then(|(a, _)| a.rsplit_once(':')).expect("GQLGATE_E2E_DSN");
        let server = Database {
            host: host.into(),
            port: port.parse().unwrap(),
            user: user.into(),
            password: password.into(),
            max_open_conns: 2,
            max_idle_conns: 1,
            ..Default::default()
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros();
        let name = format!("gqlgate_ut_gate_{now}_{}", NEXT.fetch_add(1, Relaxed));
        let admin = Db::open(&server).unwrap();
        let env = Env { admin, server, path: std::env::temp_dir().join(format!("{name}.yaml")), name };
        env.sql(&format!("CREATE DATABASE {}", env.name)).await;
        Some(env)
    }

    async fn sql(&self, sql: &str) {
        self.admin.exec(sql, &[]).await.unwrap();
    }

    async fn table(&self, name: &str, columns: &str) {
        self.sql(&format!("CREATE TABLE {}.{name} ({columns})", self.name)).await;
    }

    /// Writes the config; `extra` is a flow mapping body merged into server:.
    fn write(&self, server: &str, top: &str) {
        self.write_with(SECRET, server, "", top);
    }

    fn write_with(&self, secret: &str, server: &str, jwt: &str, top: &str) {
        let Database { host, port, user, password, .. } = &self.server;
        let yaml = format!(
            "version: 1\n\
             database: {{host: {host}, port: {port}, user: {user}, password: {password:?}, schema: {}}}\n\
             server: {{{server}}}\n\
             jwt: {{algorithm: HS256, secret: {secret}, anonymous_role: anonymous, {jwt}}}\n\
             roles: {{anonymous: {{tables: {{\"*\": {{select: true}}}}}}}}\n{top}\n",
            self.name
        );
        std::fs::write(&self.path, yaml).unwrap();
    }

    async fn open(&self) -> Result<std::sync::Arc<Gate>, String> {
        let cfg = Config::load(&self.path).map_err(|e| e.to_string())?;
        let opts = GateOptions { config_path: Some(self.path.clone()), registry: Registry::default() };
        Gate::open(cfg, opts).await.map_err(|e| e.to_string())
    }

    async fn drop(self) {
        self.sql(&format!("DROP DATABASE {}", self.name)).await;
        self.admin.close().await;
        _ = std::fs::remove_file(&self.path);
    }
}

fn tables(gate: &Gate) -> Vec<String> {
    gate.tables().iter().map(|t| t.to_string()).collect()
}

fn text(r: Result<(), impl Display>) -> String {
    r.err().map(|e| e.to_string()).unwrap_or_default()
}

async fn healthy(addr: &str) -> bool {
    let request = async {
        let mut conn = TcpStream::connect(addr).await?;
        conn.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await?;
        let mut body = String::new();
        conn.read_to_string(&mut body).await?;
        std::io::Result::Ok(body)
    };
    request.await.is_ok_and(|b| b.starts_with("HTTP/1.1 200") && b.ends_with("ok"))
}

async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(100)).await;
    }
}

async fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_swaps_or_rejects() {
    let Some(env) = Env::new().await else { return };
    env.table("a", "id BIGINT PRIMARY KEY").await;
    env.table("b", "id BIGINT PRIMARY KEY").await;
    env.write("", "");
    let gate = env.open().await.unwrap();
    assert_eq!(tables(&gate), ["a", "b"]);

    env.write("", "schema_gen: {tables: {exclude: [b]}}");
    gate.reload().await.unwrap();
    assert_eq!(tables(&gate), ["a"]);

    // Every rejected reload keeps the previous config.
    env.write("", "schema_gen: {tables: {exclude: [a, b]}}");
    let err = text(gate.reload().await);
    assert!(err.starts_with("reload: schema ") && err.contains("contains no exposable base tables"), "{err}");
    env.write("", "tabels: {}");
    assert!(text(gate.reload().await).starts_with("reload: parse config: "));
    env.write("port: 9999", "");
    assert_eq!(text(gate.reload().await), "reload rejected: server host/port/path changed — restart required");
    env.write("", "hooks: {tables: {a: {before_insert: [nope]}}}");
    assert!(text(gate.reload().await).starts_with("reload: hooks.tables.a.before_insert references hook \"nope\""));
    std::fs::remove_file(&env.path).unwrap();
    assert!(text(gate.reload().await).starts_with("reload: read config: open "));
    assert_eq!(tables(&gate), ["a"]);

    // Tokens are signed with the secret the verifier uses now.
    let claims = || Map::from([("sub".into(), Value::Int(1)), ("exp".into(), Value::Int(4_000_000_000))]);
    let signed = |g: &Gate| {
        let mut c = claims();
        c.insert("iat".into(), Value::Int(1));
        g.sign_token(c).unwrap()
    };
    let before = signed(&gate);
    env.write_with(&SECRET.replace("e2e", "new"), "", "", "");
    gate.reload().await.unwrap();
    assert_ne!(before, signed(&gate));

    gate.close().await;
    let cfg = {
        env.write("", "");
        Config::load(&env.path).unwrap()
    };
    let no_path = Gate::open(cfg, GateOptions::default()).await.unwrap();
    assert!(text(no_path.reload().await).starts_with("reload: no config path"));
    no_path.close().await;
    env.drop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_reload_follows_the_file() {
    let Some(env) = Env::new().await else { return };
    env.table("a", "id BIGINT PRIMARY KEY").await;
    env.table("b", "id BIGINT PRIMARY KEY").await;
    let hot = "hot_reload: true, reload_interval_seconds: 1";
    env.write(hot, "");
    let gate = env.open().await.unwrap();
    // An edit between opening and serving counts as well.
    env.write(hot, "schema_gen: {tables: {exclude: [b]}}");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = tokio::spawn({
        let gate = gate.clone();
        async move { gate.serve(listener, async { _ = stopped.await }).await }
    });
    eventually("b is gone", async || tables(&gate) == ["a"]).await;

    // A broken edit keeps the previous config serving; fixing it recovers.
    std::fs::write(&env.path, "nonsense: [").unwrap();
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(tables(&gate), ["a"]);
    assert!(healthy(&addr).await);
    env.write(hot, "schema_gen: {tables: {exclude: [a]}}");
    eventually("only b is left", async || tables(&gate) == ["b"]).await;

    stop.send(()).unwrap();
    timeout(Duration::from_secs(10), serving).await.unwrap().unwrap().unwrap();
    assert!(!healthy(&addr).await);
    // The watcher stopped with the server.
    env.write(hot, "");
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(tables(&gate), ["b"]);
    gate.close().await;
    env.drop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_tables_are_checked() {
    let Some(env) = Env::new().await else { return };
    env.table("a", "id BIGINT PRIMARY KEY").await;
    env.table("ids", "id BIGINT PRIMARY KEY, role VARCHAR(20), username VARCHAR(20), roles TEXT").await;
    env.table("grants", "user_id BIGINT, role VARCHAR(20)").await;
    let db = &env.name;
    let no_login = "username_column: \"\", password_column: \"\"";
    for (lookup, want) in [
        ("table: nope".to_owned(), format!("jwt.role_lookup: identity table {db}.nope does not exist")),
        (
            "table: ids".to_owned(),
            format!(
                "jwt.role_lookup: table {db}.ids has no column \"password\" (configured as password_column; set it to \"\" to skip this check if it does not apply)"
            ),
        ),
        (
            format!("table: ids, id_column: uid, {no_login}"),
            format!(
                "jwt.role_lookup: table {db}.ids has no column \"uid\" (configured as id_column; set it to \"\" to skip this check if it does not apply)"
            ),
        ),
        (
            format!("table: ids, {no_login}, allowed_roles_column: extra"),
            format!("jwt.role_lookup: column {db}.ids.extra (configured as allowed_roles_column) does not exist"),
        ),
        (
            format!("table: ids, {no_login}, allowed_roles_table: {{table: nope}}"),
            format!("jwt.role_lookup.allowed_roles_table: table {db}.nope does not exist"),
        ),
        (
            format!("table: ids, {no_login}, allowed_roles_table: {{table: grants, role_column: r}}"),
            format!(
                "jwt.role_lookup.allowed_roles_table: column {db}.grants.r (configured as role_column) does not exist"
            ),
        ),
        (format!("table: ids, {no_login}"), String::new()),
        (format!("table: ids, {no_login}, allowed_roles_column: roles"), String::new()),
        (format!("table: ids, {no_login}, allowed_roles_table: {{table: grants}}"), String::new()),
    ] {
        env.write_with(SECRET, "", &format!("role_lookup: {{{lookup}}}"), "");
        match env.open().await {
            Ok(gate) => {
                assert_eq!(want, "", "{lookup}");
                gate.close().await;
            }
            Err(err) => assert_eq!(err, want, "{lookup}"),
        }
    }
    env.drop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_waits_for_the_schema_and_stops() {
    let Some(env) = Env::new().await else { return };
    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    let config = |wait: u32| {
        env.write(&format!("port: {port}"), "");
        let yaml = std::fs::read_to_string(&env.path).unwrap();
        std::fs::write(&env.path, yaml.replace("schema: ", &format!("startup_wait_seconds: {wait}, schema: ")))
            .unwrap();
    };
    let start = || {
        let (stop, stopped) = oneshot::channel::<()>();
        let path = env.path.clone();
        (stop, tokio::spawn(async move { run(&path, Registry::default(), async { _ = stopped.await }).await }))
    };

    // Fails right away without a wait.
    config(0);
    let (_stop, failed) = start();
    let err = text(timeout(Duration::from_secs(10), failed).await.unwrap().unwrap());
    assert!(err.contains("contains no exposable base tables"), "{err}");

    // Told to stop while waiting.
    config(60);
    let (stop, waiting) = start();
    sleep(Duration::from_secs(1)).await;
    stop.send(()).unwrap();
    assert_eq!(text(timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap()), "context canceled");

    // Comes up once the schema is seeded.
    let (stop, running) = start();
    sleep(Duration::from_secs(1)).await;
    assert!(!healthy(&addr).await);
    env.table("a", "id BIGINT PRIMARY KEY").await;
    eventually("the gateway is up", async || healthy(&addr).await).await;
    let (_stop, second) = start();
    let err = text(timeout(Duration::from_secs(10), second).await.unwrap().unwrap());
    assert_eq!(err, format!("listen tcp {addr}: bind: address already in use"));
    stop.send(()).unwrap();
    assert_eq!(text(timeout(Duration::from_secs(10), running).await.unwrap().unwrap()), "");
    env.drop().await;
}

/// A seeder creates tables one by one: a config naming one that is not there
/// yet is retried during the startup wait, like an empty schema.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_waits_for_a_configured_table() {
    let Some(env) = Env::new().await else { return };
    env.table("a", "id BIGINT PRIMARY KEY").await;
    let port = free_port().await;
    let addr = format!("127.0.0.1:{port}");
    env.write(&format!("port: {port}"), "tables: {b: {description: seeded later}}");
    let yaml = std::fs::read_to_string(&env.path).unwrap();
    std::fs::write(&env.path, yaml.replace("schema: ", "startup_wait_seconds: 60, schema: ")).unwrap();

    let (stop, stopped) = oneshot::channel::<()>();
    let path = env.path.clone();
    let running = tokio::spawn(async move { run(&path, Registry::default(), async { _ = stopped.await }).await });
    sleep(Duration::from_secs(1)).await;
    assert!(!running.is_finished() && !healthy(&addr).await);
    env.table("b", "id BIGINT PRIMARY KEY").await;
    eventually("the gateway is up", async || healthy(&addr).await).await;
    stop.send(()).unwrap();
    assert_eq!(text(timeout(Duration::from_secs(10), running).await.unwrap().unwrap()), "");
    env.drop().await;
}

#[tokio::test]
async fn unreachable_database() {
    // Needs no database: nothing listens on port 1.
    let database = Database {
        host: "127.0.0.1".into(),
        port: 1,
        user: "root".into(),
        schema: "x".into(),
        max_open_conns: 1,
        ..Default::default()
    };
    let cfg = Config { database, ..Default::default() };
    let err = Gate::open(cfg, GateOptions::default()).await.err().unwrap().to_string();
    assert_eq!(err, "cannot reach database at 127.0.0.1:1: dial tcp 127.0.0.1:1: connect: connection refused");
}
