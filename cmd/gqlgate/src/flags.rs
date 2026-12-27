//! The command line, in the conventions of Go's flag package: one or two
//! dashes, `-name value` or `-name=value`, durations like `1h30m`.

use std::path::PathBuf;

pub const USAGE: &str = r#"Usage of gqlgate:
  -claims string
    	extra claims for -print-token, as a JSON object (default "{}")
  -config string
    	path to the YAML config (default "gqlgate.yaml")
  -healthcheck
    	ask the gateway running on this machine whether it is up and exit (0 = healthy)
  -print-token string
    	print a signed dev JWT and exit (HS* only); the value is the role, or the user id when jwt.role_lookup is configured
  -ttl duration
    	token lifetime for -print-token (default 24h0m0s)
"#;

#[derive(Clone, Debug, PartialEq)]
pub struct Flags {
    pub config: PathBuf,
    pub print_token: String,
    pub claims: String,
    /// Nanoseconds; negative mints an expired token.
    pub ttl: i64,
    pub healthcheck: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            config: "gqlgate.yaml".into(),
            print_token: String::new(),
            claims: "{}".into(),
            ttl: 24 * HOUR,
            healthcheck: false,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    Run(Flags),
    Help,
    /// What is wrong with the command line.
    Invalid(String),
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Parsed {
    let mut flags = Flags::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        // The first argument that is no flag ends them, and so does "--".
        let Some(name) = arg.strip_prefix('-').filter(|n| !n.is_empty()) else { break };
        let name = name.strip_prefix('-').unwrap_or(name);
        if name.is_empty() {
            break;
        }
        if name.starts_with(['-', '=']) {
            return Parsed::Invalid(format!("bad flag syntax: {arg}"));
        }
        let (name, value) = match name.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (name, None),
        };
        if name == "healthcheck" {
            flags.healthcheck = match value.as_deref() {
                None | Some("1" | "t" | "T" | "true" | "TRUE" | "True") => true,
                Some("0" | "f" | "F" | "false" | "FALSE" | "False") => false,
                Some(v) => {
                    return Parsed::Invalid(format!("invalid boolean value {v:?} for -healthcheck: parse error"));
                }
            };
            continue;
        }
        if !["config", "print-token", "claims", "ttl"].contains(&name) {
            if ["h", "help"].contains(&name) {
                return Parsed::Help;
            }
            return Parsed::Invalid(format!("flag provided but not defined: -{name}"));
        }
        let Some(value) = value.or_else(|| args.next()) else {
            return Parsed::Invalid(format!("flag needs an argument: -{name}"));
        };
        match name {
            "config" => flags.config = value.into(),
            "print-token" => flags.print_token = value,
            "claims" => flags.claims = value,
            _ => match parse_duration(&value) {
                Some(ttl) => flags.ttl = ttl,
                None => return Parsed::Invalid(format!("invalid value {value:?} for flag -ttl: parse error")),
            },
        }
    }
    Parsed::Run(flags)
}

const SECOND: i64 = 1_000_000_000;
const HOUR: i64 = 3600 * SECOND;

/// Parses a duration in the form of Go's time.ParseDuration ("300ms",
/// "-1.5h", "2h45m") into nanoseconds.
fn parse_duration(s: &str) -> Option<i64> {
    let (sign, mut rest) = match s.strip_prefix(['-', '+']) {
        Some(rest) if s.starts_with('-') => (-1, rest),
        Some(rest) => (1, rest),
        None => (1, s),
    };
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total: i64 = 0;
    while !rest.is_empty() {
        let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
        let (whole, tail) = rest.split_at(digits(rest));
        let (fraction, tail) = match tail.strip_prefix('.') {
            Some(t) => t.split_at(digits(t)),
            None => ("", tail),
        };
        if whole.is_empty() && fraction.is_empty() {
            return None;
        }
        let end = tail.find(|c: char| c == '.' || c.is_ascii_digit()).unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(end);
        let unit = match unit {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => SECOND,
            "m" => 60 * SECOND,
            "h" => HOUR,
            _ => return None,
        };
        let whole: i64 = if whole.is_empty() { 0 } else { whole.parse().ok()? };
        let part = if fraction.is_empty() { 0.0 } else { format!("0.{fraction}").parse::<f64>().ok()? * unit as f64 };
        total = total.checked_add(whole.checked_mul(unit)?)?.checked_add(part as i64)?;
        rest = tail;
    }
    Some(sign * total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(args: &[&str]) -> Parsed {
        parse(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn flags_in_every_form() {
        assert_eq!(parse_all(&[]), Parsed::Run(Flags::default()));
        let want = Flags {
            config: "a.yaml".into(),
            print_token: "author".into(),
            claims: r#"{"sub": 1}"#.into(),
            ttl: 90 * 60 * SECOND,
            healthcheck: false,
        };
        for args in [
            &["-config", "a.yaml", "-print-token", "author", "-claims", r#"{"sub": 1}"#, "-ttl", "1h30m"][..],
            &["--config=a.yaml", "--print-token=author", r#"-claims={"sub": 1}"#, "--ttl", "1h30m"],
            &["-config", "a.yaml", "-print-token=author", r#"-claims={"sub": 1}"#, "-ttl=1.5h", "rest", "-x"],
        ] {
            assert_eq!(parse_all(args), Parsed::Run(want.clone()), "{args:?}");
        }
        let healthy = Flags { healthcheck: true, ..Flags::default() };
        assert_eq!(parse_all(&["-healthcheck", "--", "-x"]), Parsed::Run(healthy));
        assert_eq!(parse_all(&["-healthcheck=false"]), Parsed::Run(Flags::default()));
    }

    #[test]
    fn bad_command_lines() {
        for help in ["-h", "-help", "--help"] {
            assert_eq!(parse_all(&[help]), Parsed::Help);
        }
        for (args, want) in [
            (&["-port", "1"][..], "flag provided but not defined: -port"),
            (&["-config"], "flag needs an argument: -config"),
            (&["-ttl", "1 day"], "invalid value \"1 day\" for flag -ttl: parse error"),
            (&["-healthcheck=maybe"], "invalid boolean value \"maybe\" for -healthcheck: parse error"),
            (&["---config"], "bad flag syntax: ---config"),
            (&["-=x"], "bad flag syntax: -=x"),
        ] {
            assert_eq!(parse_all(args), Parsed::Invalid(want.into()));
        }
    }

    #[test]
    fn durations() {
        for (s, want) in [
            ("24h", Some(24 * HOUR)),
            ("1h30m", Some(5400 * SECOND)),
            ("1.5s", Some(1_500_000_000)),
            (".5m", Some(30 * SECOND)),
            ("-1h", Some(-HOUR)),
            ("+10ms", Some(10_000_000)),
            ("3us7ns", Some(3_007)),
            ("0", Some(0)),
            ("", None),
            ("-", None),
            ("5", None),
            ("5d", None),
            (".s", None),
            ("9999999999h", None),
        ] {
            assert_eq!(parse_duration(s), want, "{s:?}");
        }
    }
}
