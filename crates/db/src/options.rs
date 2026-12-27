//! Connection options, in the vocabulary of a go-sql-driver DSN.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{Local, LocalResult, NaiveDateTime, Offset, TimeDelta, TimeZone as _, Utc};
use mysql_async::{Opts, OptsBuilder, SslOpts};

use crate::DbError;

/// Go's database/sql settings of the gateway.
const MAX_LIFETIME: Duration = Duration::from_secs(5 * 60);
const DEFAULT_MAX_OPEN: usize = 10;
const DEFAULT_MAX_IDLE: usize = 5;
/// go-sql-driver's default `maxAllowedPacket`.
const DEFAULT_MAX_PACKET: usize = 64 << 20;
/// Statements kept prepared per connection. A gateway repeats a moderate
/// number of statement shapes; each one holds a parse tree and possibly a
/// plan in the server session.
const STATEMENT_CACHE: usize = 64;

/// The `tls` parameter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsMode {
    #[default]
    Off,
    /// `true`: encrypted, certificate and host name verified.
    Verify,
    /// `skip-verify`: encrypted, any certificate accepted.
    SkipVerify,
    /// `preferred`: like `skip-verify` when the server offers TLS, else plain.
    Preferred,
}

/// The `loc` parameter: the zone DATETIME/TIMESTAMP values are in on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimeZone {
    #[default]
    Utc,
    Local,
    Named(chrono_tz::Tz),
}

impl TimeZone {
    fn parse(name: &str) -> Result<Self, DbError> {
        match name {
            "" | "UTC" => Ok(TimeZone::Utc),
            "Local" => Ok(TimeZone::Local),
            _ => name.parse().map(TimeZone::Named).map_err(|_| other(format!("unknown time zone {name}"))),
        }
    }

    /// A wall clock reading in this zone, as UTC.
    pub(crate) fn to_utc(self, wall: NaiveDateTime) -> NaiveDateTime {
        match self {
            TimeZone::Utc => wall,
            TimeZone::Local => zoned_to_utc(&Local, wall),
            TimeZone::Named(tz) => zoned_to_utc(&tz, wall),
        }
    }

    /// The wall clock reading in this zone at a UTC time.
    pub(crate) fn to_wall(self, utc: NaiveDateTime) -> NaiveDateTime {
        let seconds = match self {
            TimeZone::Utc => return utc,
            TimeZone::Local => Local.offset_from_utc_datetime(&utc).fix().local_minus_utc(),
            TimeZone::Named(tz) => tz.offset_from_utc_datetime(&utc).fix().local_minus_utc(),
        };
        utc.checked_add_signed(TimeDelta::seconds(seconds.into())).unwrap_or(utc)
    }
}

fn zoned_to_utc<Z: chrono::TimeZone>(tz: &Z, wall: NaiveDateTime) -> NaiveDateTime {
    let seconds = match tz.offset_from_local_datetime(&wall) {
        LocalResult::Single(o) | LocalResult::Ambiguous(o, _) => o.fix().local_minus_utc(),
        // Skipped by a clock change: read it with the offset in force before.
        LocalResult::None => {
            let before = wall.checked_sub_signed(TimeDelta::days(1)).unwrap_or(wall);
            tz.offset_from_utc_datetime(&before).fix().local_minus_utc()
        }
    };
    wall.checked_sub_signed(TimeDelta::seconds(seconds.into())).unwrap_or(wall)
}

/// Everything needed to connect and to size the pool.
#[derive(Clone, Debug)]
pub struct DbOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// The default database; empty = none.
    pub schema: String,
    /// Hard cap on connections; 0 = unlimited.
    pub max_open_conns: usize,
    /// Idle connections kept open; 0 = none.
    pub max_idle_conns: usize,
    /// How long a connection may be reused.
    pub max_lifetime: Duration,
    /// Prepared statements kept open per connection; 0 = none.
    pub statement_cache: usize,
    pub tls: TlsMode,
    pub loc: TimeZone,
    /// Bounds connecting, login included.
    pub connect_timeout: Option<Duration>,
    /// Bounds each wait for the server.
    pub read_timeout: Option<Duration>,
    /// Extends `read_timeout` while a statement is being sent; without a
    /// `read_timeout` it has no effect.
    pub write_timeout: Option<Duration>,
    /// Largest statement text sent; 0 = left to the server.
    pub max_allowed_packet: usize,
    /// Tried in order until the server accepts one.
    pub charsets: Vec<String>,
    pub collation: String,
    /// UPDATE reports matched instead of changed rows.
    pub client_found_rows: bool,
    pub columns_with_alias: bool,
    pub compress: bool,
    pub multi_statements: bool,
    pub check_liveness: bool,
    pub allow_cleartext_passwords: bool,
    pub allow_old_passwords: bool,
    /// Have the server stop a statement whose caller stopped waiting (KILL
    /// QUERY on a separate connection), instead of only hanging up on it.
    pub stop_abandoned: bool,
    /// Bound times are truncated to a multiple of this.
    pub time_truncate: Duration,
    pub connection_attributes: Vec<(String, String)>,
    /// Session variables (raw SQL values) set on every new connection.
    pub session: BTreeMap<String, String>,
}

impl Default for DbOptions {
    /// What the gateway always asks for: times, utf8mb4, matched rows.
    fn default() -> Self {
        DbOptions {
            host: "127.0.0.1".to_owned(),
            port: 3306,
            user: String::new(),
            password: String::new(),
            schema: String::new(),
            max_open_conns: DEFAULT_MAX_OPEN,
            max_idle_conns: DEFAULT_MAX_IDLE,
            max_lifetime: MAX_LIFETIME,
            statement_cache: STATEMENT_CACHE,
            tls: TlsMode::Off,
            loc: TimeZone::Utc,
            connect_timeout: None,
            read_timeout: None,
            write_timeout: None,
            max_allowed_packet: DEFAULT_MAX_PACKET,
            charsets: vec!["utf8mb4".to_owned()],
            collation: String::new(),
            client_found_rows: true,
            columns_with_alias: false,
            compress: false,
            multi_statements: false,
            check_liveness: true,
            allow_cleartext_passwords: false,
            allow_old_passwords: false,
            stop_abandoned: true,
            time_truncate: Duration::ZERO,
            connection_attributes: Vec::new(),
            session: BTreeMap::new(),
        }
    }
}

impl TryFrom<&gqlgate_config::Database> for DbOptions {
    type Error = DbError;

    fn try_from(cfg: &gqlgate_config::Database) -> Result<Self, DbError> {
        let mut opts = DbOptions {
            host: cfg.host.trim_start_matches('[').trim_end_matches(']').to_owned(),
            port: u16::try_from(cfg.port).map_err(|_| other(format!("invalid port {}", cfg.port)))?,
            user: cfg.user.clone(),
            password: cfg.password.clone(),
            schema: cfg.schema.clone(),
            max_open_conns: usize::try_from(cfg.max_open_conns).unwrap_or(0),
            max_idle_conns: usize::try_from(cfg.max_idle_conns).unwrap_or(0),
            ..DbOptions::default()
        };
        opts.apply_params(&cfg.params)?;
        Ok(opts)
    }
}

impl DbOptions {
    /// Parses `[user[:password]@][tcp[(host:port)]]/db[?params]`. The
    /// gateway's forced parameters (utf8mb4, matched rows) apply first.
    pub fn from_dsn(dsn: &str) -> Result<Self, DbError> {
        let mut opts = DbOptions::default();
        // The last '/' splits, since the password may contain one.
        let (left, right) = dsn
            .rsplit_once('/')
            .ok_or_else(|| other("invalid DSN: missing the slash separating the database name".to_owned()))?;
        let address = match left.rsplit_once('@') {
            Some((login, address)) => {
                let (user, password) = login.split_once(':').unwrap_or((login, ""));
                opts.user = user.to_owned();
                opts.password = password.to_owned();
                address
            }
            None => left,
        };
        let (net, addr) = match address.split_once('(') {
            Some((net, rest)) => {
                let addr = rest.strip_suffix(')').ok_or_else(|| {
                    other(if rest.contains(')') {
                        "invalid DSN: did you forget to escape a param value?".to_owned()
                    } else {
                        "invalid DSN: network address not terminated (missing closing brace)".to_owned()
                    })
                })?;
                (net, addr)
            }
            None => (address, ""),
        };
        if !matches!(net, "" | "tcp") {
            return Err(other(format!("default addr for network '{net}' unknown")));
        }
        if !addr.is_empty() {
            (opts.host, opts.port) = split_address(addr)?;
        }
        let (schema, params) = right.split_once('?').unwrap_or((right, ""));
        opts.schema = unescape(schema, false).map_err(|e| other(format!("invalid dbname {schema:?}: {e}")))?;
        opts.apply_params(params)?;
        Ok(opts)
    }

    /// Applies a DSN query string; a later parameter wins.
    fn apply_params(&mut self, params: &str) -> Result<(), DbError> {
        for param in params.split('&') {
            let Some((key, value)) = param.split_once('=') else { continue };
            match key {
                "charset" => self.charsets = value.split(',').map(str::to_owned).collect(),
                "collation" => self.collation = value.to_owned(),
                "loc" => self.loc = TimeZone::parse(&unescape(value, true)?)?,
                "tls" => self.tls = parse_tls(value)?,
                "timeout" => self.connect_timeout = positive(parse_duration(value)?),
                "readTimeout" => self.read_timeout = positive(parse_duration(value)?),
                "writeTimeout" => self.write_timeout = positive(parse_duration(value)?),
                "timeTruncate" => {
                    self.time_truncate = parse_duration(value)
                        .map_err(|e| other(format!("invalid timeTruncate value: {value}, error: {e}")))?;
                }
                "maxAllowedPacket" => {
                    self.max_allowed_packet =
                        value.parse().map_err(|_| other(format!("strconv.Atoi: parsing {value:?}: invalid syntax")))?;
                }
                "clientFoundRows" => self.client_found_rows = parse_bool(value)?,
                "columnsWithAlias" => self.columns_with_alias = parse_bool(value)?,
                "compress" => self.compress = parse_bool(value)?,
                "multiStatements" => self.multi_statements = parse_bool(value)?,
                "checkConnLiveness" => self.check_liveness = parse_bool(value)?,
                "allowCleartextPasswords" => self.allow_cleartext_passwords = parse_bool(value)?,
                "allowOldPasswords" => self.allow_old_passwords = parse_bool(value)?,
                // Checked but without effect: times are always decoded,
                // arguments always bound, LOCAL INFILE never served, native
                // passwords always allowed.
                "parseTime" | "interpolateParams" | "allowAllFiles" | "allowNativePasswords" | "rejectReadOnly" => {
                    parse_bool(value)?;
                }
                "allowFallbackToPlaintext" => {
                    if parse_bool(value)? && self.tls == TlsMode::SkipVerify {
                        self.tls = TlsMode::Preferred;
                    }
                }
                "connectionAttributes" => {
                    self.connection_attributes = unescape(value, true)
                        .map_err(|e| other(format!("invalid connectionAttributes value: {e}")))?
                        .split(',')
                        .filter_map(|a| a.split_once(':'))
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                        .collect();
                }
                "serverPubKey" => {
                    return Err(other(format!("invalid value / unknown server pub key name: {value}")));
                }
                "strict" => {
                    return Err(other(
                        "strict mode has been removed. See https://github.com/go-sql-driver/mysql/wiki/strict-mode"
                            .to_owned(),
                    ));
                }
                _ => {
                    self.session.insert(key.to_owned(), unescape(value, true)?);
                }
            }
        }
        Ok(())
    }

    /// `host:port`, for messages.
    pub(crate) fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The statements that prepare a new session. The first list holds
    /// alternatives: one must succeed, later ones are fallbacks.
    pub(crate) fn session_setup(&self) -> (Vec<String>, Option<String>) {
        let names = self
            .charsets
            .iter()
            .map(|cs| match self.collation.as_str() {
                "" => format!("SET NAMES {cs}"),
                collation => format!("SET NAMES {cs} COLLATE {collation}"),
            })
            .collect();
        let vars: Vec<String> = self.session.iter().map(|(k, v)| format!("{k} = {v}")).collect();
        (names, (!vars.is_empty()).then(|| format!("SET {}", vars.join(", "))))
    }

    /// The driver options, with TLS unless `plain`.
    pub(crate) fn driver_opts(&self, plain: bool) -> Opts {
        let mut b = OptsBuilder::default()
            .ip_or_hostname(self.host.clone())
            .tcp_port(self.port)
            .user(Some(self.user.clone()))
            .db_name(Some(self.schema.clone()).filter(|s| !s.is_empty()))
            .pass(Some(self.password.clone()).filter(|s| !s.is_empty()))
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(15)))
            .prefer_socket(false)
            // Our own cache knows whether a statement was already prepared.
            .stmt_cache_size(0)
            // The driver applies this limit to results too, where there must
            // be none; statement size is checked against ours before sending.
            // Setting both also saves the round trip that would read them.
            .max_allowed_packet(Some(1 << 30))
            .wait_timeout(Some(28_800))
            .client_found_rows(self.client_found_rows)
            .enable_cleartext_plugin(self.allow_cleartext_passwords)
            .secure_auth(!self.allow_old_passwords);
        if self.compress {
            b = b.compression(mysql_async::Compression::fast());
        }
        for (k, v) in &self.connection_attributes {
            b = b.connect_attribute(k.clone(), v.clone());
        }
        if !plain {
            b = b.ssl_opts(self.ssl_opts());
        }
        b.into()
    }

    fn ssl_opts(&self) -> Option<SslOpts> {
        if self.tls == TlsMode::Off {
            return None;
        }
        // rustls refuses to guess when several crypto providers are linked
        // in. An already installed one is as good.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        if self.tls != TlsMode::Verify {
            return Some(
                SslOpts::default().with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true),
            );
        }
        // The system's roots on top of the bundled ones, for private CAs.
        let native = rustls_native_certs::load_native_certs();
        for e in &native.errors {
            tracing::debug!(error = %e, "skipping a system certificate");
        }
        let mut probe = rustls::RootCertStore::empty();
        let roots = native
            .certs
            .into_iter()
            .filter(|c| probe.add(c.clone()).is_ok())
            .map(|c| c.as_ref().to_vec().into())
            .collect();
        Some(SslOpts::default().with_root_certs(roots))
    }
}

fn other(message: String) -> DbError {
    DbError::Other(message)
}

fn positive(d: Duration) -> Option<Duration> {
    (!d.is_zero()).then_some(d)
}

fn split_address(addr: &str) -> Result<(String, u16), DbError> {
    let bare = |h: &str| h.trim_start_matches('[').trim_end_matches(']').to_owned();
    match addr.rsplit_once(':') {
        // A colon inside an unbracketed or unfinished IPv6 address is no port.
        Some((host, port)) if !port.contains(']') && (!host.contains(':') || host.starts_with('[')) => {
            let port = port.parse().map_err(|_| other(format!("invalid port {port:?}")))?;
            Ok((bare(host), port))
        }
        _ => Ok((bare(addr), 3306)),
    }
}

fn parse_bool(value: &str) -> Result<bool, DbError> {
    match value {
        "1" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "false" | "FALSE" | "False" => Ok(false),
        _ => Err(other(format!("invalid bool value: {value}"))),
    }
}

fn parse_tls(value: &str) -> Result<TlsMode, DbError> {
    if let Ok(on) = parse_bool(value) {
        return Ok(if on { TlsMode::Verify } else { TlsMode::Off });
    }
    match value.to_lowercase().as_str() {
        "" => Ok(TlsMode::Off),
        "skip-verify" => Ok(TlsMode::SkipVerify),
        "preferred" => Ok(TlsMode::Preferred),
        _ => Err(other(format!("invalid value / unknown config name: {}", unescape(value, true)?))),
    }
}

/// Go's `time.ParseDuration`, for non-negative durations ("1m30s", "1.5h").
fn parse_duration(text: &str) -> Result<Duration, DbError> {
    let invalid = || other(format!("time: invalid duration {text:?}"));
    let mut rest = text.strip_prefix('+').unwrap_or(text);
    if rest == "0" {
        return Ok(Duration::ZERO);
    }
    if rest.is_empty() {
        return Err(invalid());
    }
    let mut total = Duration::ZERO;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
        let (number, tail) = rest.split_at(digits);
        let unit_len = tail.find(|c: char| c.is_ascii_digit() || c == '.').unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(unit_len);
        let seconds = match unit {
            "ns" => 1e-9,
            "us" | "µs" | "μs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            "" => return Err(other(format!("time: missing unit in duration {text:?}"))),
            _ => return Err(other(format!("time: unknown unit {unit:?} in duration {text:?}"))),
        };
        let number: f64 = number.parse().map_err(|_| invalid())?;
        let part = Duration::try_from_secs_f64(number * seconds).map_err(|_| invalid())?;
        total = total.checked_add(part).ok_or_else(invalid)?;
        rest = tail;
    }
    Ok(total)
}

/// Percent-decoding; `plus` also turns '+' into a space (query strings).
fn unescape(text: &str, plus: bool) -> Result<String, DbError> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&c, tail)) = rest.split_first() {
        rest = tail;
        match c {
            b'%' => {
                let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
                let (Some(hi), Some(lo)) = (hex(tail.first()), hex(tail.get(1))) else {
                    let bad: String = std::iter::once('%').chain(tail.iter().take(2).map(|b| *b as char)).collect();
                    return Err(other(format!("invalid URL escape {bad:?}")));
                };
                out.push((hi * 16 + lo) as u8);
                rest = tail.get(2..).unwrap_or_default();
            }
            b'+' if plus => out.push(b' '),
            _ => out.push(c),
        }
    }
    String::from_utf8(out).map_err(|_| other(format!("invalid UTF-8 in {text:?}")))
}

/// The zero time: what a zero date decodes to, and what binds as one.
pub(crate) fn zero_time() -> NaiveDateTime {
    chrono::DateTime::<Utc>::from_timestamp(-62_135_596_800, 0).unwrap_or_default().naive_utc()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(s: &str) -> NaiveDateTime {
        s.parse().unwrap()
    }

    #[test]
    fn dsn() {
        let o = DbOptions::from_dsn("root@tcp(gqlgate-dev-tidb:4000)/").unwrap();
        assert_eq!((o.host.as_str(), o.port, o.user.as_str()), ("gqlgate-dev-tidb", 4000, "root"));
        assert_eq!((o.password.as_str(), o.schema.as_str()), ("", ""));
        assert!(o.client_found_rows);
        assert_eq!(o.session_setup(), (vec!["SET NAMES utf8mb4".to_owned()], None));

        let o = DbOptions::from_dsn("u:p@ss:w/rd@tcp([::1]:4001)/my%20db?a=1").unwrap();
        assert_eq!((o.user.as_str(), o.password.as_str()), ("u", "p@ss:w/rd"));
        assert_eq!((o.host.as_str(), o.port, o.schema.as_str()), ("::1", 4001, "my db"));
        assert_eq!(o.address(), "[::1]:4001");

        let o = DbOptions::from_dsn("/db").unwrap();
        assert_eq!((o.host.as_str(), o.port, o.schema.as_str()), ("127.0.0.1", 3306, "db"));
        let o = DbOptions::from_dsn("tcp(host)/").unwrap();
        assert_eq!((o.host.as_str(), o.port), ("host", 3306));
        let o = DbOptions::from_dsn("tcp([fe80::1])/").unwrap();
        assert_eq!((o.host.as_str(), o.port), ("fe80::1", 3306));

        for (dsn, want) in [
            ("nope", "invalid DSN: missing the slash separating the database name"),
            ("tcp(a:1/", "invalid DSN: network address not terminated (missing closing brace)"),
            ("tcp(a:1)/x?loc=Europe/Berlin", "invalid DSN: did you forget to escape a param value?"),
            ("unix(/tmp/x)/", "default addr for network 'unix' unknown"),
        ] {
            assert_eq!(DbOptions::from_dsn(dsn).unwrap_err().to_string(), want, "{dsn}");
        }
    }

    #[test]
    fn params() {
        let o = DbOptions::from_dsn(
            "/?timeout=1.5s&readTimeout=1m30s&writeTimeout=250ms&collation=utf8mb4_bin&loc=Europe%2FBerlin\
             &maxAllowedPacket=1048576&interpolateParams=true&parseTime=true&charset=nope,utf8mb4&compress=1\
             &tidb_mem_quota_query=1000&sql_mode=%27ANSI%27&columnsWithAlias=true&connectionAttributes=a:b,c:d&junk",
        )
        .unwrap();
        assert_eq!(o.connect_timeout, Some(Duration::from_millis(1500)));
        assert_eq!(o.read_timeout, Some(Duration::from_secs(90)));
        assert_eq!(o.write_timeout, Some(Duration::from_millis(250)));
        assert_eq!(o.max_allowed_packet, 1 << 20);
        assert_eq!(o.loc, TimeZone::Named(chrono_tz::Europe::Berlin));
        assert!(o.compress && o.columns_with_alias);
        assert_eq!(o.connection_attributes.len(), 2);
        let (names, vars) = o.session_setup();
        assert_eq!(names, ["SET NAMES nope COLLATE utf8mb4_bin", "SET NAMES utf8mb4 COLLATE utf8mb4_bin"]);
        assert_eq!(vars.as_deref(), Some("SET sql_mode = 'ANSI', tidb_mem_quota_query = 1000"));

        for (value, want) in [
            ("true", TlsMode::Verify),
            ("0", TlsMode::Off),
            ("Skip-Verify", TlsMode::SkipVerify),
            ("preferred", TlsMode::Preferred),
        ] {
            assert_eq!(DbOptions::from_dsn(&format!("/?tls={value}")).unwrap().tls, want);
        }
        for (param, want) in [
            ("tls=custom", "invalid value / unknown config name: custom"),
            ("clientFoundRows=maybe", "invalid bool value: maybe"),
            ("timeout=5", "time: missing unit in duration \"5\""),
            ("timeout=5x", "time: unknown unit \"x\" in duration \"5x\""),
            ("timeout=", "time: invalid duration \"\""),
            ("loc=Mars", "unknown time zone Mars"),
            ("x=%zz", "invalid URL escape \"%zz\""),
            ("maxAllowedPacket=big", "strconv.Atoi: parsing \"big\": invalid syntax"),
        ] {
            assert_eq!(DbOptions::from_dsn(&format!("/?{param}")).unwrap_err().to_string(), want, "{param}");
        }
    }

    #[test]
    fn from_config() {
        let mut cfg = gqlgate_config::Database {
            host: "[::1]".to_owned(),
            port: 4000,
            user: "root".to_owned(),
            password: "p@s/s?".to_owned(),
            schema: "shop".to_owned(),
            params: "tls=preferred&tidb_x=1".to_owned(),
            max_open_conns: 7,
            max_idle_conns: -1,
            ..Default::default()
        };
        let o = DbOptions::try_from(&cfg).unwrap();
        assert_eq!((o.address().as_str(), o.password.as_str(), o.schema.as_str()), ("[::1]:4000", "p@s/s?", "shop"));
        assert_eq!((o.max_open_conns, o.max_idle_conns, o.tls), (7, 0, TlsMode::Preferred));
        assert_eq!(o.max_lifetime, Duration::from_secs(300));
        assert!(o.client_found_rows && o.session.contains_key("tidb_x"));
        cfg.port = 70_000;
        assert_eq!(DbOptions::try_from(&cfg).unwrap_err().to_string(), "invalid port 70000");
        cfg.port = 4000;
        cfg.params = "timeout=1".to_owned();
        assert!(crate::Db::open(&cfg).is_err());
    }

    #[test]
    fn zones() {
        assert_eq!(zero_time(), time("0001-01-01T00:00:00"));
        let berlin = TimeZone::Named(chrono_tz::Europe::Berlin);
        for (wall, utc) in [
            ("2024-01-15T12:00:00", "2024-01-15T11:00:00"),
            ("2024-07-15T12:00:00", "2024-07-15T10:00:00"),
            // Skipped hour: read with the winter offset.
            ("2024-03-31T02:30:00", "2024-03-31T01:30:00"),
        ] {
            assert_eq!(berlin.to_utc(time(wall)), time(utc), "{wall}");
        }
        assert_eq!(berlin.to_wall(time("2024-07-15T10:00:00")), time("2024-07-15T12:00:00"));
        assert_eq!(
            TimeZone::Local.to_wall(TimeZone::Local.to_utc(time("2024-05-05T05:05:05"))),
            time("2024-05-05T05:05:05")
        );
    }
}
