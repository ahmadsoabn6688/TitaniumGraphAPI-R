use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;

use crate::error::{ConfigError, bail};
use crate::filtering::{CustomOperator, FilterableColumns};
use crate::gofmt::quote;
use crate::json_types::JsonType;
use crate::native::NativeQuery;
use crate::subscriptions::Subscriptions;
use crate::tables::TableConfig;
use crate::yaml::{self, Decoder, Fatal, NodeId, Target, yaml_fields, yaml_struct};

/// The root of the YAML document.
///
/// Maps are keyed by the user's names. A `None` map value is an entry written
/// without a body (`posts:`); it means the same as an empty entry unless
/// validation rejects it.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub version: i64,
    pub database: Database,
    pub server: Server,
    pub jwt: Jwt,
    pub schema_gen: SchemaGen,
    pub roles: BTreeMap<String, Option<Role>>,
    pub hooks: HooksConfig,
    /// Shapes individual tables and views in the API: logical primary keys,
    /// declared relationships, custom GraphQL names, descriptions and
    /// deprecations (see [`TableConfig`]). Keyed by SQL table name.
    pub tables: BTreeMap<String, Option<TableConfig>>,
    /// Named object shapes for JSON columns. A column opts in with
    /// `tables.<t>.columns.<c>.json_type`; without that, a JSON column stays
    /// the opaque JSON scalar. Keyed by GraphQL type name.
    pub json_types: BTreeMap<String, Option<JsonType>>,
    /// Read-only parameterized SQL statements exposed as root query fields
    /// (see [`NativeQuery`]). Keyed by query name, which is also the default
    /// root field name.
    pub native_queries: BTreeMap<String, Option<NativeQuery>>,
    /// Mistakes in the file that do not make it invalid: unknown keys inside
    /// the types that also have a short form (permissions, column, root field
    /// and JSON field settings, native query arguments and columns), which
    /// are ignored. `select: {allow: true, colums: [id]}` grants every column,
    /// so show them to the developer. Each is a complete message with line
    /// and path. Not part of what the config says: ignored by `==`.
    pub warnings: Vec<String>,
}

impl PartialEq for Config {
    fn eq(&self, other: &Self) -> bool {
        // Spelled out, so that a new field cannot be forgotten.
        let Config {
            version,
            database,
            server,
            jwt,
            schema_gen,
            roles,
            hooks,
            tables,
            json_types,
            native_queries,
            warnings: _,
        } = self;
        *version == other.version
            && *database == other.database
            && *server == other.server
            && *jwt == other.jwt
            && *schema_gen == other.schema_gen
            && *roles == other.roles
            && *hooks == other.hooks
            && *tables == other.tables
            && *json_types == other.json_types
            && *native_queries == other.native_queries
    }
}

/// Wires custom logic to the API. Hook names referenced here are implemented
/// in the top-level hooks/ directory (compiled into the binary). A name used
/// here with no registered implementation is a startup error.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HooksConfig {
    /// Maps a table name (or "*" for all tables) to its lifecycle hooks.
    pub tables: BTreeMap<String, Option<TableHooks>>,
}

/// The hook names to run around each write on one table. `before_*` hooks run
/// inside the mutation's transaction and can abort it by returning an error;
/// `after_*` hooks also run in the transaction (so they can still veto by
/// erroring) but see the affected-row count.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableHooks {
    pub before_insert: Vec<String>,
    pub after_insert: Vec<String>,
    pub before_update: Vec<String>,
    pub after_update: Vec<String>,
    pub before_delete: Vec<String>,
    pub after_delete: Vec<String>,
}

/// The TiDB/MySQL connection and the schema to expose.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Database {
    pub host: String,
    pub port: i64,
    pub user: String,
    pub password: String,
    pub schema: String,
    pub params: String,
    pub max_open_conns: i64,
    pub max_idle_conns: i64,
    pub query_timeout_seconds: i64,
    /// Makes the gateway retry startup for this long while the database is
    /// unreachable or its schema is not yet populated (e.g. a seeder is still
    /// running, or the DB container is still booting). 0 = fail fast. The
    /// `GQLGATE_WAIT_DB` env var overrides it. This is why the gateway
    /// tolerates starting before its dependencies without external
    /// orchestration.
    pub startup_wait_seconds: i64,
}

impl Database {
    /// The data source name in go-sql-driver/mysql form. parseTime is always
    /// forced on so DATETIME/TIMESTAMP decode into times; clientFoundRows
    /// makes UPDATE report matched rows (not changed rows), which is what
    /// affected_rows means in the GraphQL API.
    pub fn dsn(&self) -> String {
        let mut params = "parseTime=true&charset=utf8mb4&clientFoundRows=true".to_owned();
        if !self.params.is_empty() {
            params = params + "&" + &self.params;
        }
        format!("{}:{}@tcp({}:{})/{}?{params}", self.user, self.password, self.host, self.port, self.schema)
    }
}

/// The HTTP endpoint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Server {
    pub host: String,
    pub port: i64,
    pub path: String,
    pub graphiql: bool,
    /// Logs generated SQL + args (user data) and request timings.
    pub debug: bool,
    /// Sends the database's own error messages, and their `db_error_number`,
    /// to clients instead of the client-safe ones. They can quote SQL, key
    /// names and values of columns the role cannot read: development only.
    pub expose_db_errors: bool,
    pub cors: Cors,
    /// Caps selection-set nesting to stop abusive recursive queries over
    /// relationship fields. Default 15 (deep enough for GraphiQL's
    /// introspection query); -1 disables the check.
    pub max_query_depth: i64,
    /// Caps the operation definitions of one document: a request runs one of
    /// them, yet every one is parsed and validated. Default 50; -1 = no limit.
    pub max_operations: i64,
    /// Caps the aliased fields of the operation that runs, fragments
    /// expanded: aliases are how one small request asks for the same
    /// expensive field many times. Default 100; -1 = no limit.
    pub max_aliases: i64,
    /// Caps the estimated cost of the operation that runs: every field that
    /// reads the database costs the product of the page sizes of the lists
    /// above it (`first`/`limit`, else schema_gen.default_page_size, at most
    /// max_page_size). Default 50000; -1 = no limit.
    pub max_query_cost: i64,
    /// Watches the config file and rebuilds the schemas/roles/hooks in place
    /// when it changes, a dev convenience. Connection settings and the listen
    /// host/port/path cannot change this way (they require a restart). Leave
    /// off in production.
    pub hot_reload: bool,
    /// How often the config file is polled when `hot_reload` is on. Default
    /// 2. (Polling is used rather than filesystem events because it is
    /// reliable across Docker bind mounts.)
    pub reload_interval_seconds: i64,
    /// Caps the number of rows one request may read for its response (every
    /// page, relationship batch, vector search and mutation `returning`
    /// counts). A request that goes over fails with the error code
    /// response_too_large instead of returning a huge result. Absent:
    /// [`DEFAULT_MAX_RESPONSE_ROWS`]. -1 = unlimited; 0 too, which is what it
    /// meant when unlimited was the default. Always set once loaded.
    pub max_response_rows: Option<i64>,
    /// Caps the size of the encoded JSON response; a larger one is replaced
    /// by a response_too_large error. Absent: [`DEFAULT_MAX_RESPONSE_BYTES`];
    /// -1 (or 0) = unlimited. Always set once loaded.
    pub max_response_bytes: Option<i64>,
    /// Caps how many root fields of one query operation run at the same time
    /// (each on its own pooled connection). 0 (the default) picks
    /// min(4, database.max_open_conns/2), at least 1; 1 runs them one after
    /// another. Mutations always run serially. Above 1 it must be less than
    /// database.max_open_conns.
    pub max_parallel_root_fields: i64,
    /// Caps the GraphQL requests over HTTP that are validated or executed at
    /// the same time; one more is answered 503 (too_many_requests) at once
    /// instead of queueing for a pooled connection. Health checks and
    /// WebSockets do not count. Default 4 times database.max_open_conns; -1 = no
    /// limit.
    pub max_concurrent_requests: i64,
    /// Caps the open client connections (WebSockets included); the listener
    /// stops accepting while it is reached. Fixed at startup. Default 10000;
    /// -1 = no limit.
    pub max_connections: i64,
    /// How long a client may take to send a request body; a slower one is
    /// answered 408 and disconnected. Default 10; -1 = no limit.
    pub read_timeout_seconds: i64,
    /// Sends `Strict-Transport-Security: max-age=<n>` with every response.
    /// Default 0 = no header (TLS usually ends at a proxy, which should set
    /// it).
    pub hsts_max_age_seconds: i64,
    /// Answers `__schema` and `__type` (and suggests similar names in
    /// validation errors); `roles.<name>.introspection` overrides it per
    /// role. `None` (unset) = on.
    pub introspection: Option<bool>,
    /// Live queries over WebSocket.
    pub subscriptions: Subscriptions,
}

/// The default `server.max_response_rows`: a page of max_page_size rows with
/// a few relationship batches fits, a dump of a large table does not.
pub const DEFAULT_MAX_RESPONSE_ROWS: i64 = 10_000;
/// The default `server.max_response_bytes` (10 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: i64 = 10 << 20;

impl Server {
    /// The cap on the rows one request reads; None = unlimited.
    pub fn response_row_limit(&self) -> Option<u64> {
        positive_limit(self.max_response_rows)
    }

    /// The cap on the size of one encoded response; None = unlimited.
    pub fn response_byte_limit(&self) -> Option<u64> {
        positive_limit(self.max_response_bytes)
    }
}

/// A response limit as a cap: -1 and 0 mean none.
fn positive_limit(limit: Option<i64>) -> Option<u64> {
    limit.and_then(|n| u64::try_from(n).ok()).filter(|n| *n > 0)
}

/// Cross-origin access (useful when GraphiQL or a SPA runs on a different
/// origin during dev).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cors {
    pub enabled: bool,
    pub allowed_origins: Vec<String>,
}

/// Token *verification*. gqlgate never issues tokens.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Jwt {
    /// The only accepted signing algorithm (alg header allowlist of exactly
    /// one entry). One of HS256/384/512, RS256/384/512, ES256/384/512.
    pub algorithm: String,
    /// The shared secret for HS* algorithms. Supports `${ENV_VAR}`.
    pub secret: String,
    /// Accepts a secret that looks like a placeholder (`change-me`,
    /// `example`, ...) or a short repeated pattern. Such secrets are shipped
    /// in sample files, so anyone could sign tokens with them: for a local
    /// demo only. Default false.
    pub allow_insecure_secret: bool,
    /// A PEM file with the public key for RS*/ES* algorithms.
    pub public_key_file: String,
    /// Optional iss check.
    pub issuer: String,
    /// Optional aud check.
    pub audience: String,
    /// The clock skew tolerated for exp, nbf and iat; at most
    /// [`MAX_LEEWAY_SECONDS`].
    pub leeway_seconds: i64,
    /// Refuses tokens that stay valid for longer than this from now (exp
    /// minus now), so that a token minted with a far-away exp cannot be used
    /// for ever. 0 (the default) = no cap.
    pub max_token_lifetime_seconds: i64,
    /// A dot path into the claims that yields the role string, e.g. "role" or
    /// "app_metadata.role" or "https://myapp/claims.role". Ignored when
    /// `role_lookup` is configured.
    pub role_claim: String,
    /// When set, resolves the role from an identity table in the database
    /// instead of a token claim: the JWT carries only the user id.
    pub role_lookup: RoleLookup,
    /// Assumed when no Authorization header is present. If empty,
    /// unauthenticated requests are rejected with 401.
    pub anonymous_role: String,
    /// A dot path to the claim listing the roles the caller may switch to
    /// with the role header (a JSON array of role names, or one
    /// comma-separated string). The role from role_claim / role_lookup stays
    /// the default and is always allowed. Alternatively the list comes from
    /// the database (role_lookup.allowed_roles_column / _table).
    pub allowed_roles_claim: String,
    /// The request header a client sends to act as one of its allowed roles
    /// for that request. Default "X-Gqlgate-Role". A requested role outside
    /// the allowed list is rejected with 403; without an allowed-roles source
    /// only the caller's own role may be requested.
    pub role_header: String,
}

/// The default `jwt.role_header`.
pub const DEFAULT_ROLE_HEADER: &str = "X-Gqlgate-Role";

/// The largest `jwt.leeway_seconds`: more stops being clock skew and keeps
/// expired tokens alive.
pub const MAX_LEEWAY_SECONDS: i64 = 300;

impl Jwt {
    /// Whether the allowed roles come from the identity database
    /// (role_lookup.allowed_roles_column or _table).
    pub fn allowed_roles_from_db(&self) -> bool {
        !self.role_lookup.allowed_roles_column.is_empty() || self.role_lookup.allowed_roles_table.is_some()
    }

    /// Whether any allowed-roles source is set.
    pub fn allowed_roles_configured(&self) -> bool {
        !self.allowed_roles_claim.is_empty() || self.allowed_roles_from_db()
    }
}

/// The identity table your signup service maintains. gqlgate reads the
/// `role_column` from it (matched on `id_column` by the token's `id_claim`),
/// and checks the `active_column` when set; the username/password columns are
/// only validated to exist at startup so the contract with your signup code
/// is checked early.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoleLookup {
    /// The identity table; setting it enables DB role resolution.
    pub table: String,
    /// Schema of the identity table. Defaults to database.schema. The table
    /// does NOT have to be exposed through GraphQL (exclude it if you don't
    /// want it queryable).
    pub schema: String,
    /// The JWT claim (dot path) holding the user id. Default "sub".
    pub id_claim: String,
    /// Matched against the id claim value. Default "id".
    pub id_column: String,
    /// Holds the role name. Default "role".
    pub role_column: String,
    /// A column that must be true (non-zero) for the user to be let in: a
    /// user whose value is false or NULL is refused like an unknown one, so a
    /// deactivated account loses access with its next request (after the
    /// cached lookup expires, see `cache_seconds`). "" (the default) = no
    /// check.
    pub active_column: String,
    /// `username_column` and `password_column` are your signup service's
    /// columns. They default to "username" and "password" and are checked to
    /// exist at startup; set explicitly to "" to skip the check.
    pub username_column: Option<String>,
    pub password_column: Option<String>,
    /// Caches id->role lookups. 0 (default) queries on every request, so role
    /// changes and deletions take effect immediately. It applies to the
    /// allowed-roles lookup too.
    pub cache_seconds: i64,
    /// A column of the identity table listing the roles the user may switch
    /// to with the role header: a JSON array of role names or a
    /// comma-separated string. Optional.
    pub allowed_roles_column: String,
    /// Lists the allowed roles one row per (user, role) instead. Optional; at
    /// most one allowed-roles source may be set.
    pub allowed_roles_table: Option<AllowedRolesTable>,
}

impl RoleLookup {
    /// Whether DB role resolution is configured.
    pub fn enabled(&self) -> bool {
        !self.table.is_empty()
    }
}

/// A (user id, role) table holding the roles each user may switch to with the
/// role header.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AllowedRolesTable {
    pub table: String,
    /// Defaults to the identity table's schema.
    pub schema: String,
    /// Matched against the role_lookup id claim. Default "user_id".
    pub id_column: String,
    /// Holds one role name per row. Default "role".
    pub role_column: String,
}

/// Tunes GraphQL generation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchemaGen {
    pub tables: TableFilter,
    pub default_page_size: i64,
    pub max_page_size: i64,
    /// Developer-defined comparison operators added to the
    /// `<Scalar>_comparison_exp` types of the scalars they apply to.
    pub custom_operators: Vec<CustomOperator>,
    /// The GraphQL scalar of row counts (`<t>_aggregate.count`,
    /// `<t>_connection.total_count` and `mutation_response.affected_rows`):
    /// "Int" (the default, unchanged from earlier versions: GraphQL's 32-bit
    /// Int, so a count above 2147483647 fails the field) or "BigInt" (64-bit,
    /// recommended for new deployments and large tables; it changes the
    /// declared type of those fields, which matters to generated clients).
    pub count_type: String,
    /// Uses the TiDB table and column COMMENTs as the GraphQL descriptions of
    /// the generated object types and column fields (a description under
    /// `tables:` still wins). Off by default: comments written for DBAs
    /// become visible in every role's schema.
    pub descriptions_from_comments: bool,
    /// The result type of the bulk mutations (`insert_<t>`, `update_<t>`,
    /// `delete_<t>`): "per_table" (the default) gives each table its own
    /// `<t>_mutation_response` with affected_rows and returning, all
    /// implementing the mutation_response interface; "shared" keeps the
    /// single mutation_response OBJECT with affected_rows only (no returning)
    /// that earlier versions generated, for clients whose generated types or
    /// caches depend on that typename.
    pub mutation_response: String,
}

/// Values accepted by `schema_gen.mutation_response`.
pub const MUTATION_RESPONSE_PER_TABLE: &str = "per_table";
pub const MUTATION_RESPONSE_SHARED: &str = "shared";

/// Count scalar names accepted by `schema_gen.count_type`.
pub const COUNT_TYPE_BIG_INT: &str = "BigInt";
pub const COUNT_TYPE_INT: &str = "Int";

/// Narrows which tables of the schema are exposed. An empty include list means
/// "all tables". Exclude wins over include.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableFilter {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

/// Maps table names (or "*" as fallback for any table) to permissions, and
/// grants native queries by name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Role {
    pub tables: BTreeMap<String, Option<TablePerm>>,
    /// Grants native queries to the role, keyed by query name (there is no
    /// wildcard). The permission takes the select shape: allow, columns
    /// (readable result columns), filter (a row filter over the result
    /// columns, `:jwt.<claim>` bound as parameters), the filter surface keys,
    /// and presets: server-forced ARGUMENT values (":jwt.<claim>" or a
    /// literal) that the client cannot set or override.
    pub native_queries: BTreeMap<String, Option<OpPerm>>,
    /// Overrides server.introspection for this role.
    pub introspection: Option<bool>,
}

/// Per-operation permissions for one table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TablePerm {
    pub select: Option<OpPerm>,
    pub insert: Option<OpPerm>,
    pub update: Option<OpPerm>,
    pub delete: Option<OpPerm>,
}

/// The permission for a single operation. In YAML it may be written either as
/// a bare boolean (shorthand for allow-everything / deny):
///
/// ```yaml
/// select: true
/// ```
///
/// or as a full object:
///
/// ```yaml
/// select:
///   allow: true
///   columns: ["id", "title"]        # for select: readable; insert/update: writable
///   filter: "author_id = :jwt.sub"  # row-level filter, claims bound as params
///   check: "status IN ('draft', 'review')"  # insert/update: every written row must satisfy it
///   presets:                        # insert/update: server-forced column values
///     author_id: ":jwt.sub"
/// ```
///
/// select additionally shapes the role's `where` surface (all optional; the
/// default is every readable column, every operator, every relationship):
///
/// ```yaml
/// select:
///   allow: true
///   filterable_columns:             # columns usable in where (+ per-column operators)
///     id: all
///     title: [_eq, _ilike, _starts_with]
///   filter_operators: [_eq, _in, _is_null, _ilike]  # table-wide operator allow-list
///   filter_relationships: [author]  # relationships usable in where ([] = none)
///   subscribe: true                 # live queries over WebSocket (default false)
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpPerm {
    pub allow: bool,
    pub columns: Vec<String>,
    pub filter: String,
    pub presets: BTreeMap<String, String>,
    /// Lets the role subscribe to the table's read root fields (live queries
    /// over WebSocket, re-polled with this same permission). select (and
    /// native query grants) only; default false.
    pub subscribe: bool,
    /// A row condition (same SQL + `:jwt.<claim>` syntax as `filter`) that
    /// every row an insert writes, or an update leaves behind, must satisfy;
    /// otherwise the whole mutation is rolled back. insert/update only.
    pub check: String,
    /// Restricts which readable columns appear in the role's
    /// `<table>_bool_exp`, optionally with per-column operator lists.
    /// `None` = every readable column. select only.
    pub filterable_columns: Option<FilterableColumns>,
    /// A table-wide operator allow-list, intersected with any per-column
    /// list. `None` = every operator; empty = none (no column filtering, and
    /// so no relationship filters either). select only.
    pub filter_operators: Option<Vec<String>>,
    /// The relationship fields usable in where. `None` = every relationship
    /// the role can follow; empty = none. select only.
    pub filter_relationships: Option<Vec<String>>,
}

impl OpPerm {
    pub(crate) fn has_filter_surface(&self) -> bool {
        self.filterable_columns.is_some() || self.filter_operators.is_some() || self.filter_relationships.is_some()
    }
}

yaml_struct!(Config, "config.Config" {
    "version" => version,
    "database" => database,
    "server" => server,
    "jwt" => jwt,
    "schema_gen" => schema_gen,
    "roles" => roles,
    "hooks" => hooks,
    "tables" => tables,
    "json_types" => json_types,
    "native_queries" => native_queries,
});
yaml_struct!(HooksConfig, "config.HooksConfig" { "tables" => tables });
yaml_struct!(TableHooks, "config.TableHooks" {
    "before_insert" => before_insert,
    "after_insert" => after_insert,
    "before_update" => before_update,
    "after_update" => after_update,
    "before_delete" => before_delete,
    "after_delete" => after_delete,
});
yaml_struct!(Database, "config.Database" {
    "host" => host,
    "port" => port,
    "user" => user,
    "password" => password,
    "schema" => schema,
    "params" => params,
    "max_open_conns" => max_open_conns,
    "max_idle_conns" => max_idle_conns,
    "query_timeout_seconds" => query_timeout_seconds,
    "startup_wait_seconds" => startup_wait_seconds,
});
yaml_struct!(Server, "config.Server" {
    "host" => host,
    "port" => port,
    "path" => path,
    "graphiql" => graphiql,
    "debug" => debug,
    "expose_db_errors" => expose_db_errors,
    "cors" => cors,
    "max_query_depth" => max_query_depth,
    "hot_reload" => hot_reload,
    "reload_interval_seconds" => reload_interval_seconds,
    "max_response_rows" => max_response_rows,
    "max_response_bytes" => max_response_bytes,
    "max_parallel_root_fields" => max_parallel_root_fields,
    "subscriptions" => subscriptions,
    "max_operations" => max_operations,
    "max_aliases" => max_aliases,
    "max_query_cost" => max_query_cost,
    "max_concurrent_requests" => max_concurrent_requests,
    "max_connections" => max_connections,
    "read_timeout_seconds" => read_timeout_seconds,
    "hsts_max_age_seconds" => hsts_max_age_seconds,
    "introspection" => introspection,
});
yaml_struct!(Cors, "config.CORS" { "enabled" => enabled, "allowed_origins" => allowed_origins });
yaml_struct!(Jwt, "config.JWT" {
    "algorithm" => algorithm,
    "secret" => secret,
    "allow_insecure_secret" => allow_insecure_secret,
    "public_key_file" => public_key_file,
    "issuer" => issuer,
    "audience" => audience,
    "leeway_seconds" => leeway_seconds,
    "max_token_lifetime_seconds" => max_token_lifetime_seconds,
    "role_claim" => role_claim,
    "role_lookup" => role_lookup,
    "anonymous_role" => anonymous_role,
    "allowed_roles_claim" => allowed_roles_claim,
    "role_header" => role_header,
});
yaml_struct!(RoleLookup, "config.RoleLookup" {
    "table" => table,
    "schema" => schema,
    "id_claim" => id_claim,
    "id_column" => id_column,
    "role_column" => role_column,
    "active_column" => active_column,
    "username_column" => username_column,
    "password_column" => password_column,
    "cache_seconds" => cache_seconds,
    "allowed_roles_column" => allowed_roles_column,
    "allowed_roles_table" => allowed_roles_table,
});
yaml_struct!(AllowedRolesTable, "config.AllowedRolesTable" {
    "table" => table,
    "schema" => schema,
    "id_column" => id_column,
    "role_column" => role_column,
});
yaml_struct!(SchemaGen, "config.SchemaGen" {
    "tables" => tables,
    "default_page_size" => default_page_size,
    "max_page_size" => max_page_size,
    "custom_operators" => custom_operators,
    "count_type" => count_type,
    "descriptions_from_comments" => descriptions_from_comments,
    "mutation_response" => mutation_response,
});
yaml_struct!(TableFilter, "config.TableFilter" { "include" => include, "exclude" => exclude });
yaml_struct!(Role, "config.Role" {
    "tables" => tables,
    "native_queries" => native_queries,
    "introspection" => introspection,
});
yaml_struct!(TablePerm, "config.TablePerm" {
    "select" => select,
    "insert" => insert,
    "update" => update,
    "delete" => delete,
});
yaml_fields!(OpPerm, "config.raw" {
    "allow" => allow,
    "columns" => columns,
    "filter" => filter,
    "presets" => presets,
    "subscribe" => subscribe,
    "check" => check,
    "filterable_columns" => filterable_columns,
    "filter_operators" => filter_operators,
    "filter_relationships" => filter_relationships,
});

/// Accepts either a bool or a mapping for an operation permission.
impl Target for OpPerm {
    fn go_type() -> String {
        "config.OpPerm".into()
    }

    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        let decoded = if d.is_scalar(node) {
            let mut allow = false;
            d.nested(|d| d.unmarshal(node, &mut allow))
                .map_err(|e| Fatal(format!("operation permission must be a boolean or a mapping: {e}")))?;
            Ok(OpPerm { allow, ..OpPerm::default() })
        } else {
            let mut perm = OpPerm::default();
            d.nested(|d| d.unmarshal_fields(node, &mut perm)).map(|()| perm)
        };
        d.adopt(decoded, self)
    }
}

/// Replaces `${VAR}` references. Unset variables are an error so that a
/// missing JWT secret can never silently become "".
fn expand_env(raw: &[u8], env: Env<'_>) -> Result<Vec<u8>, ConfigError> {
    let mut out = Vec::with_capacity(raw.len());
    let mut missing: Vec<String> = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.windows(2).position(|w| w == b"${") {
        let (before, tail) = rest.split_at(start);
        out.extend_from_slice(before);
        let body = &tail[2..];
        let len = body.iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
        let name = &body[..len];
        if name.first().is_none_or(u8::is_ascii_digit) || body.get(len) != Some(&b'}') {
            out.extend_from_slice(b"${");
            rest = body;
            continue;
        }
        let name = String::from_utf8_lossy(name).into_owned();
        match env(&name) {
            Some(value) => out.extend_from_slice(value.as_encoded_bytes()),
            None => missing.push(name),
        }
        rest = &body[len + 1..];
    }
    out.extend_from_slice(rest);
    if !missing.is_empty() {
        bail!("environment variable(s) referenced in config but not set: {}", missing.join(", "));
    }
    Ok(out)
}

/// Looks up an environment variable.
pub(crate) type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

impl Config {
    /// Reads, expands and validates a YAML config file.
    pub fn load(path: impl AsRef<Path>) -> Result<Config, ConfigError> {
        let path = path.as_ref();
        match std::fs::read(path) {
            Ok(raw) => Config::parse(raw),
            Err(err) => bail!("read config: {}", read_error(path, &err)),
        }
    }

    /// Parses raw YAML into a validated config.
    pub fn parse(raw: impl AsRef<[u8]>) -> Result<Config, ConfigError> {
        Config::parse_with_env(raw.as_ref(), &|name| std::env::var_os(name))
    }

    pub(crate) fn parse_with_env(raw: &[u8], env: Env<'_>) -> Result<Config, ConfigError> {
        let expanded = expand_env(raw, env)?;
        let mut cfg = Config::default();
        // Typo'd keys are config bugs; fail loudly.
        match yaml::decode_known_fields(&expanded, &mut cfg) {
            Ok(warnings) => cfg.warnings = warnings,
            Err(err) => bail!("parse config: {err}"),
        }
        cfg.apply_database_env_overrides(env);
        cfg.apply_defaults();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Lets the environment inject the database connection, the natural way to
    /// pass credentials in docker compose / Kubernetes without editing the
    /// YAML. Environment values take PRIORITY over whatever the config file
    /// says:
    ///
    /// `GQLGATE_DB_HOST`, `GQLGATE_DB_PORT`, `GQLGATE_DB_USER`,
    /// `GQLGATE_DB_PASSWORD`, `GQLGATE_DB_SCHEMA`
    ///
    /// `GQLGATE_DB_PASSWORD` is honored even when set to the empty string (an
    /// explicitly empty password, e.g. a fresh TiDB root); the others ignore
    /// empty values.
    fn apply_database_env_overrides(&mut self, env: Env<'_>) {
        let any = |name: &str| env(name).map(|v| v.to_string_lossy().into_owned());
        let non_empty = |name: &str| any(name).filter(|v| !v.is_empty());
        if let Some(v) = non_empty("GQLGATE_DB_HOST") {
            self.database.host = v;
        }
        if let Some(port) = non_empty("GQLGATE_DB_PORT").and_then(|v| v.parse().ok()).filter(|n| *n > 0) {
            self.database.port = port;
        }
        if let Some(v) = non_empty("GQLGATE_DB_USER") {
            self.database.user = v;
        }
        if let Some(v) = any("GQLGATE_DB_PASSWORD") {
            self.database.password = v;
        }
        if let Some(v) = non_empty("GQLGATE_DB_SCHEMA") {
            self.database.schema = v;
        }
    }

    fn apply_defaults(&mut self) {
        let db = &mut self.database;
        default_str(&mut db.host, "127.0.0.1");
        default_int(&mut db.port, 4000); // TiDB default
        default_str(&mut db.user, "root");
        default_int(&mut db.max_open_conns, 10);
        default_int(&mut db.max_idle_conns, 5);
        default_int(&mut db.query_timeout_seconds, 30);
        let server = &mut self.server;
        default_str(&mut server.host, "127.0.0.1");
        default_int(&mut server.port, 8080);
        default_str(&mut server.path, "/graphql");
        default_int(&mut server.max_query_depth, 15);
        default_int(&mut server.reload_interval_seconds, 2);
        default_int(&mut server.max_parallel_root_fields, (db.max_open_conns / 2).clamp(1, 4));
        server.max_response_rows.get_or_insert(DEFAULT_MAX_RESPONSE_ROWS);
        server.max_response_bytes.get_or_insert(DEFAULT_MAX_RESPONSE_BYTES);
        default_int(&mut server.max_operations, 50);
        default_int(&mut server.max_aliases, 100);
        default_int(&mut server.max_query_cost, 50_000);
        default_int(&mut server.max_concurrent_requests, db.max_open_conns.saturating_mul(4));
        default_int(&mut server.max_connections, 10_000);
        default_int(&mut server.read_timeout_seconds, 10);
        default_str(&mut self.jwt.role_claim, "role");
        default_str(&mut self.jwt.role_header, DEFAULT_ROLE_HEADER);
        let rl = &mut self.jwt.role_lookup;
        if rl.enabled() {
            default_str(&mut rl.schema, &db.schema);
            default_str(&mut rl.id_claim, "sub");
            default_str(&mut rl.id_column, "id");
            default_str(&mut rl.role_column, "role");
            rl.username_column.get_or_insert_with(|| "username".into());
            rl.password_column.get_or_insert_with(|| "password".into());
            if let Some(at) = &mut rl.allowed_roles_table {
                default_str(&mut at.schema, &rl.schema);
                default_str(&mut at.id_column, "user_id");
                default_str(&mut at.role_column, "role");
            }
        }
        server.subscriptions.apply_defaults(db.max_open_conns);
        let sg = &mut self.schema_gen;
        default_int(&mut sg.default_page_size, 25);
        default_int(&mut sg.max_page_size, 200);
        // Int keeps existing configs' schemas unchanged; BigInt is opt-in.
        default_str(&mut sg.count_type, COUNT_TYPE_INT);
        default_str(&mut sg.mutation_response, MUTATION_RESPONSE_PER_TABLE);
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let (db, jwt, server, sg) = (&self.database, &self.jwt, &self.server, &self.schema_gen);
        if db.schema.is_empty() {
            bail!("database.schema is required (the schema whose tables are exposed)");
        }
        let alg = &jwt.algorithm;
        if !VALID_ALGORITHMS.contains(&alg.as_str()) {
            bail!("jwt.algorithm {} is not supported (use HS256/384/512, RS256/384/512 or ES256/384/512)", quote(alg));
        }
        if alg.starts_with("HS") {
            if jwt.secret.is_empty() {
                bail!("jwt.secret is required for {alg}");
            }
            if jwt.secret.len() < 32 {
                bail!("jwt.secret must be at least 32 bytes for {alg} (got {})", jwt.secret.len());
            }
            if let Some(problem) = weak_secret(&jwt.secret).filter(|_| !jwt.allow_insecure_secret) {
                bail!(
                    "jwt.secret {problem}: anyone who knows it can sign tokens for any user. Generate a secret with `openssl rand -base64 48` (jwt.allow_insecure_secret: true accepts it anyway, for a local demo only)"
                );
            }
        } else if jwt.public_key_file.is_empty() {
            bail!("jwt.public_key_file is required for {alg}");
        }
        if jwt.leeway_seconds > MAX_LEEWAY_SECONDS {
            bail!("jwt.leeway_seconds must be at most {MAX_LEEWAY_SECONDS} (got {})", jwt.leeway_seconds);
        }
        if jwt.max_token_lifetime_seconds < 0 {
            bail!("jwt.max_token_lifetime_seconds must be >= 0 (0 = no cap)");
        }
        if self.roles.is_empty() {
            bail!("at least one role must be defined under roles:");
        }
        if !jwt.anonymous_role.is_empty() && !self.roles.contains_key(&jwt.anonymous_role) {
            bail!("jwt.anonymous_role {} is not defined under roles:", quote(&jwt.anonymous_role));
        }
        if sg.default_page_size > sg.max_page_size {
            bail!(
                "schema_gen.default_page_size ({}) exceeds max_page_size ({})",
                sg.default_page_size,
                sg.max_page_size
            );
        }
        if ![COUNT_TYPE_BIG_INT, COUNT_TYPE_INT].contains(&sg.count_type.as_str()) {
            bail!("schema_gen.count_type {} is not supported (use BigInt or Int)", quote(&sg.count_type));
        }
        if ![MUTATION_RESPONSE_PER_TABLE, MUTATION_RESPONSE_SHARED].contains(&sg.mutation_response.as_str()) {
            bail!(
                "schema_gen.mutation_response {} is not supported (use per_table or shared)",
                quote(&sg.mutation_response)
            );
        }
        if jwt.role_lookup.enabled() && jwt.role_lookup.cache_seconds < 0 {
            bail!("jwt.role_lookup.cache_seconds must be >= 0");
        }
        if !jwt.role_lookup.active_column.is_empty() && !jwt.role_lookup.enabled() {
            bail!("jwt.role_lookup.active_column needs jwt.role_lookup.table (the column is read from it)");
        }
        for (key, limit) in
            [("max_response_rows", server.max_response_rows), ("max_response_bytes", server.max_response_bytes)]
        {
            if limit.is_some_and(|n| n < -1) {
                bail!("server.{key} must be >= -1 (-1 = unlimited)");
            }
        }
        if server.hsts_max_age_seconds < 0 {
            bail!("server.hsts_max_age_seconds must be >= 0 (0 = no header)");
        }
        for (key, value) in [
            ("max_operations", server.max_operations),
            ("max_aliases", server.max_aliases),
            ("max_query_cost", server.max_query_cost),
            ("max_concurrent_requests", server.max_concurrent_requests),
            ("max_connections", server.max_connections),
            ("read_timeout_seconds", server.read_timeout_seconds),
        ] {
            if value < -1 {
                bail!("server.{key} must be positive, or -1 for no limit (got {value})");
            }
        }
        let n = server.max_parallel_root_fields;
        if n < 0 {
            bail!("server.max_parallel_root_fields must be >= 0 (0 = default, 1 = serial)");
        } else if n > 1 && n >= db.max_open_conns {
            // At least one pooled connection must stay free for role lookups
            // and other requests while one wide query runs all its root fields.
            bail!(
                "server.max_parallel_root_fields ({n}) must be less than database.max_open_conns ({}): one request could take every pooled connection",
                db.max_open_conns
            );
        }
        self.validate_role_selection()?;
        self.validate_checks()?;
        self.validate_tables()?;
        self.validate_json_types()?;
        self.validate_native_queries()?;
        self.validate_subscriptions()?;
        self.validate_filter_surface()
    }

    /// Checks the allowed-roles source and the role header.
    fn validate_role_selection(&self) -> Result<(), ConfigError> {
        let jwt = &self.jwt;
        if !is_header_name(&jwt.role_header) {
            bail!("jwt.role_header {} is not a valid HTTP header name", quote(&jwt.role_header));
        }
        if ["Authorization", "Content-Type"].iter().any(|h| jwt.role_header.eq_ignore_ascii_case(h)) {
            bail!("jwt.role_header cannot be {}", jwt.role_header);
        }
        let rl = &jwt.role_lookup;
        let sources = [
            !jwt.allowed_roles_claim.is_empty(),
            !rl.allowed_roles_column.is_empty(),
            rl.allowed_roles_table.is_some(),
        ];
        if sources.iter().filter(|set| **set).count() > 1 {
            bail!(
                "jwt: set at most one of allowed_roles_claim, role_lookup.allowed_roles_column and role_lookup.allowed_roles_table"
            );
        }
        if jwt.allowed_roles_from_db() && !rl.enabled() {
            bail!(
                "jwt.role_lookup.allowed_roles_column / allowed_roles_table need jwt.role_lookup.table (the user id is matched through it)"
            );
        }
        if rl.allowed_roles_table.as_ref().is_some_and(|at| at.table.is_empty()) {
            bail!("jwt.role_lookup.allowed_roles_table.table is required");
        }
        Ok(())
    }

    /// Every (role name, table name, permissions) rule with a body.
    pub(crate) fn table_perms(&self) -> impl Iterator<Item = (&str, &str, &TablePerm)> {
        self.roles.iter().flat_map(|(role_name, role)| {
            role.iter()
                .flat_map(|role| &role.tables)
                .filter_map(move |(table, tp)| Some((role_name.as_str(), table.as_str(), tp.as_ref()?)))
        })
    }

    /// Rejects write checks where they have no meaning: a check constrains the
    /// rows a write produces, so only insert and update take one. An insert
    /// rule may not carry both filter (accepted as the check for backward
    /// compatibility) and check.
    fn validate_checks(&self) -> Result<(), ConfigError> {
        for (role, table, tp) in self.table_perms() {
            for (op, perm) in [("select", &tp.select), ("delete", &tp.delete)] {
                if perm.as_ref().is_some_and(|p| !p.check.is_empty()) {
                    bail!(
                        "role {}, table {}: check applies to insert and update only, not {op} (use filter to restrict which rows {op} sees)",
                        quote(role),
                        quote(table)
                    );
                }
            }
            if tp.insert.as_ref().is_some_and(|ins| !ins.filter.is_empty() && !ins.check.is_empty()) {
                bail!(
                    "role {}, table {}: insert has both filter and check; an insert filter is enforced as the check, so keep only check",
                    quote(role),
                    quote(table)
                );
            }
        }
        Ok(())
    }
}

impl Config {
    /// Whether callers of `role` may introspect the schema: the role's
    /// override, else server.introspection.
    pub fn introspection(&self, role: &str) -> bool {
        let own = self.roles.get(role).and_then(|r| r.as_ref()?.introspection);
        own.or(self.server.introspection).unwrap_or(true)
    }
}

const VALID_ALGORITHMS: [&str; 9] = ["HS256", "HS384", "HS512", "RS256", "RS384", "RS512", "ES256", "ES384", "ES512"];

/// Marks a secret copied from a sample file or a manifest template, such as
/// the compose default `dev-secret-change-me-...` or the Kubernetes example's
/// `replace-me-with-...`.
const PLACEHOLDER_MARKERS: [&str; 4] = ["change-me", "changeme", "replace-me", "example"];

/// Fewer distinct bytes than this make a secret a short repeated pattern, not
/// random bytes. Hex output (`openssl rand -hex 32`) has only 16 symbols and
/// must pass: a random 64-digit hex string lacks one of them about a quarter
/// of the time, but even a 32-digit one has fewer than 10 only about once in
/// ten thousand.
const MIN_DISTINCT_SECRET_BYTES: usize = 10;

/// Why an HS* secret is unfit for anything but a demo, if it is.
fn weak_secret(secret: &str) -> Option<String> {
    let lower = secret.to_ascii_lowercase();
    if let Some(marker) = PLACEHOLDER_MARKERS.iter().find(|m| lower.contains(**m)) {
        return Some(format!("looks like a placeholder (it contains {})", quote(marker)));
    }
    let distinct = secret.bytes().collect::<BTreeSet<u8>>().len();
    (distinct < MIN_DISTINCT_SECRET_BYTES)
        .then(|| format!("has only {distinct} distinct characters (a repeated pattern, not random bytes)"))
}

/// Whether `s` is an HTTP header field name (an RFC 9110 token).
fn is_header_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&c))
}

fn default_str(field: &mut String, value: &str) {
    if field.is_empty() {
        value.clone_into(field);
    }
}

pub(crate) fn default_int(field: &mut i64, value: i64) {
    if *field == 0 {
        *field = value;
    }
}

/// Describes a failed file read in the operating system's plain words:
/// `open gqlgate.yaml: no such file or directory`.
fn read_error(path: &Path, err: &std::io::Error) -> String {
    use std::io::ErrorKind;
    let (op, reason) = match err.kind() {
        ErrorKind::NotFound => ("open", "no such file or directory".to_owned()),
        ErrorKind::PermissionDenied => ("open", "permission denied".to_owned()),
        ErrorKind::IsADirectory => ("read", "is a directory".to_owned()),
        _ => {
            let text = err.to_string();
            let text = text.split(" (os error").next().unwrap_or_default();
            let mut chars = text.chars();
            ("open", chars.next().map(|c| c.to_ascii_lowercase()).into_iter().chain(chars).collect())
        }
    };
    format!("{op} {}: {reason}", path.display())
}
