//! Checks configs against recorded results of the Go gateway's config
//! package: `testdata/parity.json` holds the YAML, the environment, and the
//! error text or the decoded values.
//!
//! `GQLGATE_PARITY_FILE` names further recordings (JSON lines, also with the
//! node tree of each document) for larger, generated corpora.

use std::collections::BTreeMap;
use std::ffi::OsString;

use serde_json::{Value, json};

use crate::yaml::{Document, NodeId, NodeKind};
use crate::{Config, FilterableColumns};

/// Dumps a config value as JSON, keyed by YAML names.
pub(crate) trait Dump {
    fn dump(&self) -> Value;
}

macro_rules! dump_as_json {
    ($($ty:ty),*) => { $(impl Dump for $ty { fn dump(&self) -> Value { json!(self) } })* };
}
dump_as_json!(String, bool, i64);

impl<T: Dump> Dump for Option<T> {
    fn dump(&self) -> Value {
        self.as_ref().map_or(Value::Null, Dump::dump)
    }
}

impl<T: Dump> Dump for Vec<T> {
    fn dump(&self) -> Value {
        self.iter().map(Dump::dump).collect()
    }
}

impl<T: Dump> Dump for BTreeMap<String, T> {
    fn dump(&self) -> Value {
        Value::Object(self.iter().map(|(k, v)| (k.clone(), v.dump())).collect())
    }
}

impl Dump for FilterableColumns {
    fn dump(&self) -> Value {
        json!({"names": self.names.dump(), "ops": self.ops.dump()})
    }
}

fn str_of<'a>(case: &'a Value, key: &str) -> Option<&'a str> {
    case.get(key).and_then(Value::as_str)
}

/// The YAML of a case; `raw` holds it in base64 when it is not valid UTF-8.
fn input(case: &Value) -> Vec<u8> {
    use base64::Engine;
    match str_of(case, "raw") {
        Some(raw) => base64::engine::general_purpose::STANDARD.decode(raw).unwrap(),
        None => str_of(case, "yaml").unwrap_or_default().as_bytes().to_vec(),
    }
}

/// Compares one recorded case; the recording may list several error texts
/// where Go reports whichever problem its map iteration finds first.
fn check(case: &Value) -> Result<(), String> {
    let env = |name: &str| case.get("env")?.get(name)?.as_str().map(OsString::from);
    let got = Config::parse_with_env(&input(case), &env);
    let errors: Vec<&str> = case["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    match got {
        Ok(cfg) if !errors.is_empty() => Err(format!("accepted, want {errors:#?}\n{cfg:?}")),
        Ok(cfg) if cfg.dump() != case["value"] => {
            Err(format!("values differ\n got {}\nwant {}", cfg.dump(), case["value"]))
        }
        Ok(_) => Ok(()),
        Err(err) if errors.contains(&err.message()) => Ok(()),
        Err(err) => Err(format!("got error {:?}\nwant {errors:#?}", err.message())),
    }
}

/// The node tree in the notation of the recordings.
fn tree(doc: &Document, id: NodeId, out: &mut String) {
    let node = doc.node(id);
    let kind = match node.kind {
        NodeKind::Scalar => 's',
        NodeKind::Sequence => 'q',
        NodeKind::Mapping => 'm',
        NodeKind::Alias => 'a',
    };
    out.push_str(&format!("({kind} {} {} {}", node.line, node.tag, crate::quote(&node.value)));
    if node.kind != NodeKind::Alias {
        node.children.iter().for_each(|child| tree(doc, *child, out));
    }
    out.push(')');
}

fn check_tree(case: &Value) -> Result<(), String> {
    let Some(want) = str_of(case, "tree") else { return Ok(()) };
    let got = match Document::parse(&input(case)) {
        Ok(Some(doc)) => {
            let mut out = String::new();
            tree(&doc, doc.root(), &mut out);
            out
        }
        Ok(None) => "EOF".into(),
        Err(err) => err.to_string(),
    };
    // The line of an absent value depends on comments around it in yaml.v3. No
    // message uses it: null fits every type.
    let without_null_lines = |tree: &str| {
        let parts: Vec<&str> =
            tree.split(" !!null \"\"").map(|p| p.trim_end_matches(|c: char| c.is_ascii_digit())).collect();
        parts.join("null")
    };
    if without_null_lines(&got) == without_null_lines(want) {
        Ok(())
    } else {
        Err(format!("tree\n got {got}\nwant {want}"))
    }
}

/// Input that is rejected earlier than Go does, on purpose: bad characters are
/// found before any syntax error, and binary values have to be text.
fn differs_on_purpose(problem: &str) -> bool {
    ["UTF-8", "Unicode", "control characters", "UTF-16", "surrogate area"]
        .iter()
        .any(|part| problem.lines().find(|l| l.contains("got ")).is_some_and(|l| l.contains(part)))
}

fn run(cases: impl Iterator<Item = Value>) -> (usize, usize) {
    let (mut total, mut failed) = (0, 0);
    for case in cases {
        total += 1;
        for result in [check_tree(&case), check(&case)] {
            if let Err(problem) = result
                && !differs_on_purpose(&problem)
            {
                failed += 1;
                if failed <= 10 {
                    let name = str_of(&case, "name").unwrap_or("?");
                    eprintln!("--- {name}\n{}\n=> {problem}", String::from_utf8_lossy(&input(&case)));
                }
            }
        }
    }
    (total, failed)
}

#[test]
fn recorded_configs() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("../testdata/parity.json")).unwrap();
    assert!(cases.len() >= 60);
    let (total, failed) = run(cases.into_iter());
    assert_eq!(failed, 0, "{failed} mismatches in {total} cases");
}

#[test]
fn generated_configs() {
    let Ok(path) = std::env::var("GQLGATE_PARITY_FILE") else { return };
    let text = std::fs::read_to_string(path).unwrap();
    // yaml.v3 may drop a character at every line start once a byte order mark
    // heads its read buffer; here a second mark is text.
    let extra_mark = |case: &Value| input(case).windows(3).skip(1).any(|w| w == b"\xef\xbb\xbf");
    let cases = text.lines().map(|line| serde_json::from_str(line).unwrap());
    let (total, failed) = run(cases.filter(|case| !extra_mark(case)));
    assert_eq!(failed, 0, "{failed} mismatches in {total} cases");
}
