//! Helpers of the unit tests: per-role schemas built from YAML plus either a
//! hand-made catalog (no database) or DDL run on a throwaway TiDB database.

use std::collections::BTreeMap;
use std::future::Future;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use gqlgate_catalog::{Catalog, Column, ForeignKey, Table};
use gqlgate_config::Config;
use gqlgate_db::{Db, DbOptions};
use gqlgate_graphql::{
    ExecContext, ExecParams, FieldDef, InputValueDef, Map, Response, Schema, TypeDef, Value, execute, parse, validate,
};
use gqlgate_rbac::Identity;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

use crate::builder::{BuiltRole, Options, build_roles};
use crate::hooks::Hooks;
use crate::limits::ResponseTracker;
use crate::runtime::{RoleView, TableInfo};

/// Everything a config needs besides what a test is about.
pub(crate) const HEADER: &str = "
database: {schema: appdb}
jwt: {algorithm: HS256, secret: 0123456789abcdef0123456789abcdef}
";

/// Parses the top-level blocks a test needs (`roles:`, `tables:`,
/// `schema_gen:`, ..); `database:` and `jwt:` are filled in.
pub(crate) fn config(yaml: &str) -> Config {
    Config::parse(format!("{HEADER}{yaml}")).unwrap_or_else(|e| panic!("config: {e}\n{yaml}"))
}

/// A column as introspection would report it for this type declaration, e.g.
/// `col("title", "varchar(50)")`. Character columns get utf8mb4_bin; NOT NULL.
pub(crate) fn col(name: &str, column_type: &str) -> Column {
    let data_type = column_type.split(['(', ' ']).next().unwrap_or_default();
    let textual = matches!(data_type, "char" | "varchar" | "enum" | "set") || data_type.ends_with("text");
    let (charset, collation) = if textual { ("utf8mb4", "utf8mb4_bin") } else { ("", "") };
    Column {
        name: name.into(),
        data_type: data_type.into(),
        column_type: column_type.into(),
        charset: charset.into(),
        collation: collation.into(),
        ..Default::default()
    }
}

/// The primary key column.
pub(crate) fn pk(name: &str, column_type: &str) -> Column {
    Column { is_primary: true, ..col(name, column_type) }
}

pub(crate) fn nullable(c: Column) -> Column {
    Column { nullable: true, ..c }
}

/// A single-column foreign key.
pub(crate) fn fk(name: &str, table: &str, column: &str, ref_table: &str, ref_column: &str) -> Arc<ForeignKey> {
    Arc::new(ForeignKey {
        constraint_name: name.into(),
        table: table.into(),
        columns: vec![column.into()],
        ref_table: ref_table.into(),
        ref_columns: vec![ref_column.into()],
    })
}

pub(crate) fn catalog(tables: Vec<Table>) -> Catalog {
    Catalog::new("appdb", tables)
}

/// The built roles of one configuration.
pub(crate) struct Gate {
    /// None when built without a database.
    pub db: Option<Db>,
    pub roles: BTreeMap<Arc<str>, BuiltRole>,
}

impl Gate {
    /// Builds without a database: nothing can be executed against tables and
    /// the startup checks that need one are skipped.
    pub async fn offline(catalog: Catalog, yaml: &str) -> Result<Gate, String> {
        Self::build(None, catalog, config(yaml), Hooks::default()).await
    }

    pub async fn build(db: Option<Db>, catalog: Catalog, cfg: Config, hooks: Hooks) -> Result<Gate, String> {
        let opt = Options { db: db.clone(), catalog: Arc::new(catalog), config: Arc::new(cfg), hooks: Arc::new(hooks) };
        Ok(Gate { db, roles: build_roles(opt).await? })
    }

    fn role(&self, role: &str) -> &BuiltRole {
        self.roles.get(role).unwrap_or_else(|| panic!("no role {role}"))
    }
    pub fn schema(&self, role: &str) -> &Schema {
        &self.role(role).schema
    }
    pub fn view(&self, role: &str) -> &Arc<RoleView> {
        &self.role(role).view
    }
    pub fn table(&self, role: &str, table: &str) -> &Arc<TableInfo> {
        self.view(role).tables.get(table).unwrap_or_else(|| panic!("role {role} has no table {table}"))
    }

    /// Runs a query as `role` with the claim `sub: "u-<role>"`.
    pub async fn run(&self, role: &str, query: &str) -> Response {
        self.run_with(role, &format!(r#"{{"sub": "u-{role}"}}"#), query, "{}").await
    }

    /// Runs a query with these claims and variables (JSON objects), like the
    /// server does: parse, validate, execute.
    pub async fn run_with(&self, role: &str, claims: &str, query: &str, variables: &str) -> Response {
        self.run_in(role, context(role, claims), query, variables).await
    }

    pub async fn run_in(&self, role: &str, context: ExecContext, query: &str, variables: &str) -> Response {
        let schema = self.schema(role).clone();
        let document = match parse(query) {
            Ok(d) => Arc::new(d),
            Err(e) => return Response::from_errors(vec![e]),
        };
        let errors = validate(&schema, &document);
        if !errors.is_empty() {
            return Response::from_errors(errors);
        }
        execute(ExecParams { schema, document, operation_name: None, variables: json_map(variables), context }).await
    }

    /// Runs a query that must succeed; returns its data as JSON (keys in
    /// selection order).
    pub async fn data(&self, role: &str, query: &str) -> String {
        self.data_with(role, query, "{}").await
    }
    /// [`Gate::data`] with variables (a JSON object).
    pub async fn data_with(&self, role: &str, query: &str, variables: &str) -> String {
        let mut r = self.run_with(role, &format!(r#"{{"sub": "u-{role}"}}"#), query, variables).await;
        assert!(r.errors.is_empty(), "{query}\n{}", messages(&r));
        let mut out = Vec::new();
        r.take_data().expect("data").write_json(&mut out);
        String::from_utf8(out).expect("JSON is UTF-8")
    }
}

/// A request context as the server makes one.
pub(crate) fn context(role: &str, claims: &str) -> ExecContext {
    ExecContext::builder()
        .data(Arc::new(Identity::new(role, json_map(claims))))
        .data(Arc::new(ResponseTracker::new(0)))
        .parallelism(4)
        .build()
}

pub(crate) fn json(s: &str) -> Value {
    gqlgate_graphql::exec::parse_json(s.as_bytes()).unwrap_or_else(|e| panic!("{e}: {s}"))
}

pub(crate) fn json_map(s: &str) -> Map {
    match json(s) {
        Value::Map(m) => (*m).clone(),
        other => panic!("not an object: {other:?}"),
    }
}

/// The error messages of a response, one per line.
pub(crate) fn messages(r: &Response) -> String {
    r.errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n")
}

// --- schema inspection --------------------------------------------------------

/// The field of an object type (also of the root types).
pub(crate) fn field<'a>(s: &'a Schema, ty: &str, field: &str) -> Option<&'a FieldDef> {
    match s.get_type(ty) {
        Some(TypeDef::Object(o)) => o.fields.get(field),
        _ => None,
    }
}

pub(crate) fn input_field<'a>(s: &'a Schema, ty: &str, field: &str) -> Option<&'a InputValueDef> {
    match s.get_type(ty) {
        Some(TypeDef::InputObject(o)) => o.fields.get(field),
        _ => None,
    }
}

pub(crate) fn has_query(s: &Schema, name: &str) -> bool {
    s.query_type().fields.contains_key(name)
}

/// The names of a root type's fields, sorted and joined by spaces.
pub(crate) fn field_names(s: &Schema, ty: &str) -> String {
    match s.get_type(ty) {
        Some(TypeDef::Object(o)) => {
            let mut names: Vec<&str> = o.fields.keys().map(|n| &**n).collect();
            names.sort_unstable();
            names.join(" ")
        }
        _ => String::new(),
    }
}

// --- TiDB ---------------------------------------------------------------------

/// Runs `test` with a pool on a new database holding `ddl`, and drops the
/// database afterwards in any case. Skipped without `GQLGATE_E2E_DSN`
/// (`root@tcp(host:port)/`).
pub(crate) async fn with_db<F>(ddl: &[&str], test: impl FnOnce(Db, String) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let Ok(dsn) = std::env::var("GQLGATE_E2E_DSN") else {
        eprintln!("GQLGATE_E2E_DSN not set; skipping");
        return;
    };
    let name = format!("gqlgate_ut_schema_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    let mut options = DbOptions::from_dsn(&dsn).expect("GQLGATE_E2E_DSN");
    let admin = Db::open_with(options.clone());
    admin.exec(&format!("CREATE DATABASE {name}"), &[]).await.expect("create database");
    options.schema = name.clone();
    let db = Db::open_with(options);
    let mut created = Ok(());
    for sql in ddl {
        if created.is_ok() {
            created = db.exec(sql, &[]).await.map(|_| ()).map_err(|e| format!("{sql}: {e}"));
        }
    }
    let outcome = match created {
        Ok(()) => tokio::spawn(test(db.clone(), name.clone())).await.map_err(|e| e.into_panic()),
        Err(e) => Err(Box::new(e) as _),
    };
    db.close().await;
    admin.exec(&format!("DROP DATABASE {name}"), &[]).await.expect("drop database");
    admin.close().await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}

/// Introspects the database and builds the roles of `yaml` on it.
pub(crate) async fn gate_on(db: &Db, schema: &str, yaml: &str, hooks: Hooks) -> Result<Gate, String> {
    build_on(db, db.clone(), schema, config(yaml), hooks).await
}

/// Introspects the database through `introspect` and builds the roles of
/// `cfg` with `db` as the pool of the build.
pub(crate) async fn build_on(
    introspect: &Db,
    db: Db,
    schema: &str,
    mut cfg: Config,
    hooks: Hooks,
) -> Result<Gate, String> {
    cfg.database.schema = schema.into();
    let options = gqlgate_catalog::Options {
        include: cfg.schema_gen.tables.include.clone(),
        exclude: cfg.schema_gen.tables.exclude.clone(),
        views: cfg.named_tables(),
    };
    let catalog = gqlgate_catalog::load_with(introspect, schema, &options).await.map_err(|e| e.to_string())?;
    Gate::build(Some(db), catalog, cfg, hooks).await
}

/// `with_db` plus `gate_on`, for the common case of one configuration that
/// must build.
pub(crate) async fn with_gate<F>(ddl: &[&str], yaml: &str, test: impl FnOnce(Gate) -> F + Send + 'static)
where
    F: Future<Output = ()> + Send + 'static,
{
    let yaml = yaml.to_string();
    with_db(ddl, |db, schema| async move {
        let gate = gate_on(&db, &schema, &yaml, Hooks::default()).await.unwrap_or_else(|e| panic!("build: {e}"));
        test(gate).await;
    })
    .await;
}

// --- fault injection ----------------------------------------------------------

/// What a [`FaultProxy`] does with a statement whose text contains a pattern.
#[derive(Clone, Debug)]
pub(crate) enum Fault {
    /// Answers with this server error instead of passing the statement on.
    Error(u16, &'static str),
    /// Sends this statement to the server instead.
    Rewrite(&'static str),
    /// Never answers, so the client runs into its timeout.
    Stall,
    /// Drops the connection, as a network failure would.
    Hangup,
}

const COM_QUERY: u8 = 0x03;
const COM_STMT_PREPARE: u8 = 0x16;

#[derive(Default)]
struct ProxyState {
    statements: Mutex<Vec<String>>,
    faults: Mutex<Vec<(String, Fault)>>,
}

/// A TCP proxy in front of the test database that records the statements a
/// pool sends and makes chosen ones fail the way the database or the network
/// would. The startup checks must tell those failures apart, and a live
/// TiDB produces most of them only by chance.
pub(crate) struct FaultProxy {
    state: Arc<ProxyState>,
}

impl FaultProxy {
    /// A pool on database `schema` through a new proxy. Needs
    /// `GQLGATE_E2E_DSN` (so call it inside `with_db`).
    pub async fn open(schema: &str) -> (Db, FaultProxy) {
        let dsn = std::env::var("GQLGATE_E2E_DSN").expect("GQLGATE_E2E_DSN");
        let mut options = DbOptions::from_dsn(&dsn).expect("GQLGATE_E2E_DSN");
        let target = (options.host.clone(), options.port);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the proxy");
        options.host = "127.0.0.1".into();
        options.port = listener.local_addr().expect("the proxy's address").port();
        options.schema = schema.into();
        let state = Arc::new(ProxyState::default());
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect(target.clone()).await else { return };
                // An error only means that one side hung up.
                tokio::spawn(relay(client, server, shared.clone()));
            }
        });
        (Db::open_with(options), FaultProxy { state })
    }

    /// Applies `fault` to every statement containing `pattern`.
    pub fn on(&self, pattern: &str, fault: Fault) {
        self.state.faults.lock().push((pattern.into(), fault));
    }

    /// The statements sent so far, as the client sent them.
    pub fn statements(&self) -> Vec<String> {
        self.state.statements.lock().clone()
    }
}

async fn read_packet(r: &mut OwnedReadHalf) -> std::io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 4];
    r.read_exact(&mut head).await?;
    let mut body = vec![0; u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize];
    r.read_exact(&mut body).await?;
    Ok((head[3], body))
}

async fn write_packet(w: &mut OwnedWriteHalf, seq: u8, body: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(body.len()).expect("a packet below 16 MiB").to_le_bytes();
    let mut data = vec![len[0], len[1], len[2], seq];
    data.extend_from_slice(body);
    w.write_all(&data).await
}

/// Passes the server's bytes on as they come, and the client's packet by
/// packet so the commands (sequence number 0) can be seen and replaced. An
/// injected answer is only sent while the server has nothing in flight.
async fn relay(client: TcpStream, server: TcpStream, state: Arc<ProxyState>) -> std::io::Result<()> {
    let (mut from_client, to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let to_client = Arc::new(tokio::sync::Mutex::new(to_client));
    let back = to_client.clone();
    let downstream = async move {
        let mut buf = vec![0; 64 * 1024];
        loop {
            let n = from_server.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            back.lock().await.write_all(&buf[..n]).await?;
        }
    };
    let upstream = async move {
        loop {
            let (seq, mut body) = read_packet(&mut from_client).await?;
            if seq == 0 && matches!(body.first(), Some(&(COM_QUERY | COM_STMT_PREPARE))) {
                let text = String::from_utf8_lossy(&body[1..]).into_owned();
                let fault = state.faults.lock().iter().find(|(p, _)| text.contains(p.as_str())).map(|(_, f)| f.clone());
                state.statements.lock().push(text);
                match fault {
                    Some(Fault::Error(code, message)) => {
                        let mut err = vec![0xff];
                        err.extend(code.to_le_bytes());
                        err.extend(b"#HY000");
                        err.extend(message.as_bytes());
                        write_packet(&mut *to_client.lock().await, 1, &err).await?;
                        continue;
                    }
                    Some(Fault::Rewrite(sql)) => {
                        body.truncate(1);
                        body.extend(sql.as_bytes());
                    }
                    Some(Fault::Stall) => continue,
                    Some(Fault::Hangup) => return Ok(()),
                    None => {}
                }
            }
            write_packet(&mut to_server, seq, &body).await?;
        }
    };
    // When one side is gone both connections are closed.
    tokio::select! {
        r = downstream => r,
        r = upstream => r,
    }
}
