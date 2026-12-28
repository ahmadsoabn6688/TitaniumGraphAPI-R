//! Runs the YAML test suite (github.com/yaml/yaml-test-suite, `data`
//! branch) through the gateway's reader and the other crates, and checks the
//! benchmark inputs. Prints Markdown for RESULTS.md.
//!
//! Usage: yaml_conformance <suite data directory> [yaml.v3 verdicts]
//!
//! The verdicts are the output of `yamlv3/` (go run . <suite data directory>).

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use gqlgate_bench::yaml::{inputs, set_env};
use gqlgate_config::bench_internals::{parse_all_events, parse_first_document};
use saphyr::LoadableYamlNode;

/// A parser under test: does it accept the input?
type Accepts = fn(&[u8]) -> Result<(), String>;

fn utf8(raw: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(raw).map_err(|e| format!("not UTF-8: {e}"))
}

fn ours_first(raw: &[u8]) -> Result<(), String> {
    parse_first_document(raw).map(|_| ())
}

/// What a yaml.v3 `Decoder` would see: every document's syntax, plus the
/// node tree (anchors) of the first.
fn ours_stream(raw: &[u8]) -> Result<(), String> {
    parse_first_document(raw)?;
    parse_all_events(raw).map(|_| ())
}

fn saphyr_dom(raw: &[u8]) -> Result<(), String> {
    saphyr::Yaml::load_from_str(utf8(raw)?).map(|_| ()).map_err(|e| e.to_string())
}

fn yaml_rust2_dom(raw: &[u8]) -> Result<(), String> {
    yaml_rust2::YamlLoader::load_from_str(utf8(raw)?).map(|_| ()).map_err(|e| e.to_string())
}

/// Every document, deserialized into nothing: only syntax and structure
/// count, not whether the keys fit a Rust type.
fn serde_saphyr_any(raw: &[u8]) -> Result<(), String> {
    serde_saphyr::from_multiple::<serde::de::IgnoredAny>(utf8(raw)?).map(|_| ()).map_err(|e| e.to_string())
}

const PARSERS: &[(&str, Accepts)] = &[
    ("ours, first document (= Config::parse, yaml.v3 Unmarshal)", ours_first),
    ("ours, whole stream (= yaml.v3 Decoder)", ours_stream),
    ("saphyr 0.5 (DOM)", saphyr_dom),
    ("serde-saphyr 3.2 (all documents, IgnoredAny)", serde_saphyr_any),
    ("yaml-rust2 0.13 (DOM)", yaml_rust2_dom),
];

struct Case {
    id: String,
    name: String,
    input: Vec<u8>,
    should_error: bool,
}

/// Each test directory, or its numbered subdirectories when it holds several.
fn load(root: &Path) -> Vec<Case> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(root).expect("read the suite directory") {
        let dir = entry.expect("dir entry").path();
        let id = dir.file_name().unwrap().to_string_lossy().into_owned();
        // `name/` and `tags/` index the same tests again.
        if !dir.is_dir() || id == "name" || id == "tags" || id.starts_with('.') {
            continue;
        }
        if dir.join("in.yaml").exists() {
            dirs.push(dir);
        } else {
            let mut subs: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
            subs.retain(|s| s.join("in.yaml").exists());
            dirs.extend(subs);
        }
    }
    dirs.sort();
    dirs.into_iter()
        .map(|dir| {
            let rel = dir.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            Case {
                id: rel,
                name: std::fs::read_to_string(dir.join("===")).unwrap_or_default().trim().to_owned(),
                input: std::fs::read(dir.join("in.yaml")).unwrap(),
                should_error: dir.join("error").exists(),
            }
        })
        .collect()
}

fn run(parser: Accepts, input: &[u8]) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(|| parser(input))) {
        Ok(r) => r,
        Err(_) => Err("PANIC".to_owned()),
    }
}

/// yaml.v3's verdicts from `yamlv3/` (Go): id -> (Unmarshal ok, Decoder ok).
fn load_yamlv3(path: &Path) -> HashMap<String, (bool, bool)> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    text.lines()
        .map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let [id, first, stream] = parts[..] else { panic!("bad line in {}: {line}", path.display()) };
            (id.to_owned(), (first == "ok", stream == "ok"))
        })
        .collect()
}

/// One row of the pass table, and the failures behind it.
fn score(name: &str, cases: &[Case], accepted: &[Result<(), String>]) -> Vec<String> {
    let (mut ok_parse, mut ok_error, mut panics) = (0, 0, 0);
    let mut failed = Vec::new();
    for (case, result) in cases.iter().zip(accepted) {
        if matches!(result, Err(e) if e == "PANIC") {
            panics += 1;
        }
        match (result.is_err() == case.should_error, case.should_error) {
            (true, true) => ok_error += 1,
            (true, false) => ok_parse += 1,
            (false, _) => {
                let detail = match result {
                    Ok(()) => "accepted".to_owned(),
                    Err(e) => e.replace('\n', " "),
                };
                let want = if case.should_error { "should error" } else { "should parse" };
                failed.push(format!("{} ({want}) {}: {detail}", case.id, case.name));
            }
        }
    }
    let should_error = cases.iter().filter(|c| c.should_error).count();
    let should_parse = cases.len() - should_error;
    println!("| {name} | {ok_parse} / {should_parse} | {ok_error} / {should_error} | {panics} |");
    failed
}

fn main() {
    set_env();
    check_inputs();
    let mut args = std::env::args().skip(1);
    let root = args.next().expect("usage: yaml_conformance <yaml-test-suite data dir> [yaml.v3 verdicts]");
    let yamlv3 = args.next().map(|p| load_yamlv3(Path::new(&p)));
    let cases = load(Path::new(&root));
    let should_error = cases.iter().filter(|c| c.should_error).count();
    println!("## YAML test suite\n");
    println!("{} cases: {} should parse, {should_error} should error.\n", cases.len(), cases.len() - should_error);
    println!("| Reader | Should parse: accepted | Should error: rejected | Panics |\n|---|---:|---:|---:|");
    let results: Vec<Vec<Result<(), String>>> =
        PARSERS.iter().map(|(_, parser)| cases.iter().map(|c| run(*parser, &c.input)).collect()).collect();
    let mut failures: Vec<(String, Vec<String>)> = Vec::new();
    for ((name, _), accepted) in PARSERS.iter().zip(&results) {
        failures.push((name.to_string(), score(name, &cases, accepted)));
    }
    if let Some(v3) = &yamlv3 {
        let verdict = |id: &str, stream: bool| {
            let (first, all) = *v3.get(id).unwrap_or_else(|| panic!("yaml.v3 verdicts lack {id}"));
            if if stream { all } else { first } { Ok(()) } else { Err("error".to_owned()) }
        };
        for (name, stream) in [("yaml.v3 v3.0.1 Unmarshal (Go)", false), ("yaml.v3 v3.0.1 Decoder (Go)", true)] {
            let accepted: Vec<_> = cases.iter().map(|c| verdict(&c.id, stream)).collect();
            failures.push((name.to_owned(), score(name, &cases, &accepted)));
        }
        println!("\n### Agreement with yaml.v3 (accept/reject on the same input)\n");
        println!("| Ours | yaml.v3 | Same verdict | Differs on |\n|---|---|---:|---|");
        // PARSERS[0] and [1] are ours: first document, whole stream.
        for (ours, stream, v3_name) in [(0, false, "Unmarshal"), (1, true, "Decoder")] {
            let differ: Vec<String> = cases
                .iter()
                .zip(&results[ours])
                .filter(|(c, r)| r.is_ok() != verdict(&c.id, stream).is_ok())
                .map(|(c, r)| format!("{} (ours {})", c.id, if r.is_ok() { "accepts" } else { "rejects" }))
                .collect();
            let same = cases.len() - differ.len();
            println!("| {} | {v3_name} | {same} / {} | {} |", PARSERS[ours].0, cases.len(), differ.join(", "));
        }
    }
    println!();
    for (name, failed) in failures {
        println!("### Failures: {name} ({})\n", failed.len());
        for f in failed {
            println!("- {f}");
        }
        println!();
    }
}

/// The benchmark inputs: every reader accepts them, `Config::parse` too.
fn check_inputs() {
    for (name, text) in inputs() {
        for (parser, accepts) in PARSERS {
            if let Err(e) = accepts(text.as_bytes()) {
                panic!("{parser} rejects {name}: {e}");
            }
        }
        if let Err(e) = serde_saphyr::from_str::<serde_json::Value>(&text) {
            panic!("serde-saphyr into serde_json::Value rejects {name}: {e}");
        }
        if let Err(e) = gqlgate_config::Config::parse(&text) {
            panic!("Config::parse rejects {name}: {e}");
        }
        println!("Input {name}: {} bytes, accepted by every reader and by Config::parse.", text.len());
    }
    println!();
}
