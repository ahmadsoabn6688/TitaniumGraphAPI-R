//! Runs graphql-go's validation cases through the engine and through
//! apollo-compiler, and probes a few spec features in all three parsers.
//! Prints Markdown for RESULTS.md.

use std::collections::BTreeMap;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::validation::Valid;
use gqlgate_bench::cases::{CASES, Rule};
use gqlgate_bench::graphql::*;
use gqlgate_graphql::Schema;

fn main() {
    let ours = (harness(), boxes());
    let apollo = (apollo_schema(HARNESS_SDL), apollo_schema(BOXES_SDL));
    check_fixtures(&ours.0, &apollo.0);
    schema_parity(&ours.0, &apollo.0, "harness");
    schema_parity(&ours.1, &apollo.1, "boxes");
    cases(&ours, &apollo);
    probes(&ours.0, &apollo.0);
}

/// The benchmarks' documents parse everywhere and are valid for both
/// validators, so the timings compare the same (successful) work.
fn check_fixtures(ours: &Schema, apollo: &Valid<apollo_compiler::Schema>) {
    for (name, doc) in parse_documents() {
        gqlgate_graphql::parse(&doc).unwrap_or_else(|e| panic!("ours cannot parse {name}: {}", e.message));
        let cst = apollo_parser::Parser::new(&doc).parse();
        assert_eq!(cst.errors().len(), 0, "apollo-parser: {name}");
        async_graphql_parser::parse_query(&doc).unwrap_or_else(|e| panic!("async-graphql cannot parse {name}: {e}"));
    }
    for (name, doc) in validate_documents() {
        let errors = gqlgate_graphql::validate(ours, &gqlgate_graphql::parse(&doc).unwrap());
        assert!(errors.is_empty(), "ours: {name}: {:?}", errors.first().map(|e| &e.message));
        if let Err(e) = ExecutableDocument::parse_and_validate(apollo, &doc, "doc.graphql") {
            panic!("apollo-compiler: {name}: {}", e.errors);
        }
    }
    println!(
        "Fixtures: all parse documents parse in all three parsers; all validation documents are valid for both.\n"
    );
}

/// The SDL types that the engine's schema lacks (it drops what no root
/// reaches, as graphql-go does).
fn schema_parity(ours: &Schema, apollo: &Valid<apollo_compiler::Schema>, name: &str) {
    let missing: Vec<_> = apollo
        .types
        .keys()
        .filter(|t| !t.starts_with("__") && ours.get_type(t.as_str()).is_none())
        .map(|t| t.as_str().to_owned())
        .collect();
    println!("Schema `{name}`: types in the SDL but not in the engine's schema: {missing:?}\n");
}

/// What the case expects of the whole document.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expected {
    /// The case's rule reports errors.
    Invalid,
    /// The rule reports none and the engine's other rules none either.
    Valid,
    /// The rule reports none, but the document breaks another rule (e.g. an
    /// unused fragment in a case about fragment names).
    ValidForRuleOnly,
}

fn cases(ours: &(Schema, Schema), apollo: &(Valid<apollo_compiler::Schema>, Valid<apollo_compiler::Schema>)) {
    let mut totals: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut by_rule: BTreeMap<Rule, (usize, usize)> = BTreeMap::new();
    let mut disagreements = Vec::new();
    let mut ours_wrong = Vec::new();
    for (rule, name, use_boxes, query, expected) in CASES {
        let (schema, aschema) = if *use_boxes { (&ours.1, &apollo.1) } else { (&ours.0, &apollo.0) };
        let ours_errors = match gqlgate_graphql::parse(query) {
            Ok(doc) => gqlgate_graphql::validate(schema, &doc),
            Err(e) => vec![e],
        };
        let want = if !expected.is_empty() {
            Expected::Invalid
        } else if ours_errors.is_empty() {
            Expected::Valid
        } else {
            Expected::ValidForRuleOnly
        };
        let ours_invalid = !ours_errors.is_empty();
        if (want == Expected::Invalid) != ours_invalid && want != Expected::ValidForRuleOnly {
            ours_wrong.push(*name);
        }
        let apollo_errors: Vec<String> = match ExecutableDocument::parse_and_validate(aschema, *query, "case.graphql") {
            Ok(_) => Vec::new(),
            Err(e) => e.errors.iter().map(|d| d.error.to_string()).collect(),
        };
        let apollo_invalid = !apollo_errors.is_empty();
        let agrees = apollo_invalid == (want != Expected::Valid);
        let key = match want {
            Expected::Invalid => "expected invalid",
            Expected::Valid => "expected valid",
            Expected::ValidForRuleOnly => "valid for its rule, invalid by another",
        };
        let t = totals.entry(key).or_default();
        t.0 += usize::from(agrees);
        t.1 += 1;
        let r = by_rule.entry(*rule).or_default();
        r.0 += usize::from(agrees);
        r.1 += 1;
        if !agrees {
            let ours_first = ours_errors.first().map(|e| e.message.replace('\n', " ")).unwrap_or_default();
            let apollo_first = apollo_errors.first().cloned().unwrap_or_default().replace('\n', " ");
            disagreements.push((*rule, *name, want, ours_first, apollo_first));
        }
    }

    let (agree, total) = totals.values().fold((0, 0), |(a, t), (x, y)| (a + x, t + y));
    println!("## Validation cases: apollo-compiler against graphql-go's verdicts\n");
    println!("{agree} of {total} cases agree ({:.1}%).\n", 100.0 * agree as f64 / total as f64);
    println!("| Expected verdict | Cases | apollo-compiler agrees |\n|---|---:|---:|");
    for (k, (a, t)) in &totals {
        println!("| {k} | {t} | {a} |");
    }
    println!("\nThe engine itself disagrees with the expected verdict on {} cases: {ours_wrong:?}\n", ours_wrong.len());
    println!("| Rule | Cases | Agree |\n|---|---:|---:|");
    for (rule, (a, t)) in &by_rule {
        println!("| {rule:?} | {t} | {a} |");
    }
    println!("\n### Disagreements\n");
    println!("| Rule | Case | Expected | Engine (graphql-go) says | apollo-compiler says |\n|---|---|---|---|---|");
    for (rule, name, want, ours, apollo) in &disagreements {
        let cell = |s: &str| if s.is_empty() { "(valid)".to_owned() } else { s.replace('|', "\\|") };
        println!("| {rule:?} | {name} | {want:?} | {} | {} |", cell(ours), cell(apollo));
    }
    println!();
}

/// A feature probe: the document, and whether it is type system SDL.
const PROBES: &[(&str, &str, bool)] = &[
    ("null literal (argument)", "{ complicatedArgs { intArgField(intArg: null) } }", false),
    (
        "null literal (variable default)",
        "query Q($a: Int = null) { complicatedArgs { intArgField(intArg: $a) } }",
        false,
    ),
    (
        "block string",
        "{ complicatedArgs { stringArgField(stringArg: \"\"\"\n    multi\n      line \"quoted\"\n  \"\"\") } }",
        false,
    ),
    (
        "directive on a variable definition",
        "query Q($a: Int @deprecated) { complicatedArgs { intArgField(intArg: $a) } }",
        false,
    ),
    (
        "Unicode escape \\u{1F600} (braced, Oct 2021 spec)",
        "{ complicatedArgs { stringArgField(stringArg: \"\\u{1F600}\") } }",
        false,
    ),
    (
        "Unicode escape surrogate pair \\uD83D\\uDE00",
        "{ complicatedArgs { stringArgField(stringArg: \"\\uD83D\\uDE00\") } }",
        false,
    ),
    (
        "lone surrogate \\uD800 (invalid since Oct 2021)",
        "{ complicatedArgs { stringArgField(stringArg: \"\\uD800\") } }",
        false,
    ),
    (
        "repeatable directive definition",
        "directive @tag(name: String) repeatable on FIELD_DEFINITION | OBJECT\ntype Query { a: Int }",
        true,
    ),
    (
        "interface implementing an interface",
        "interface A { a: Int }\ninterface B implements A { a: Int }\ntype Query { b: B }",
        true,
    ),
    ("schema description", "\"\"\"The schema\"\"\" schema { query: Query }\ntype Query { a: Int }", true),
    ("anonymous operation plus a named one", "{ dog { name } } query Q { cat { name } }", false),
    // graphql-go compares a field with the fields of a fragment, but not with
    // those of a fragment spread inside that fragment.
    (
        "field conflict through a nested fragment (graphql-go overlooks it)",
        "{ dog { ...A name } } fragment A on Dog { ...B } fragment B on Dog { name: nickname }",
        false,
    ),
    ("mutation on a schema without a mutation root", "mutation { dog { name } }", false),
];

fn verdict<E: std::fmt::Display>(r: Result<(), E>) -> String {
    match r {
        Ok(()) => "accepted".to_owned(),
        Err(e) => {
            let msg = e.to_string().replace('\n', " ").replace('|', "\\|");
            let short: String = msg.chars().take(90).collect();
            format!("rejected: {short}")
        }
    }
}

fn probes(ours: &Schema, apollo: &Valid<apollo_compiler::Schema>) {
    println!("## Spec feature probes\n");
    println!(
        "Executable probes run against the harness schema; validation results are shown where the parser accepts the document.\n"
    );
    println!(
        "| Feature | ours: parse | ours: validate | apollo-parser | apollo-compiler validate | async-graphql-parser |\n|---|---|---|---|---|---|"
    );
    for (feature, doc, sdl) in PROBES {
        let ours_parse = gqlgate_graphql::parse(doc);
        let ours_validate = match (&ours_parse, sdl) {
            (Ok(d), false) => verdict(match gqlgate_graphql::validate(ours, d).first() {
                None => Ok(()),
                Some(e) => Err(e.message.clone()),
            }),
            _ => "n/a".to_owned(),
        };
        let ours_parse = verdict(ours_parse.map(|_| ()).map_err(|e| e.message));
        let cst = apollo_parser::Parser::new(doc).parse();
        let apollo_parse = verdict(match cst.errors().next() {
            None => Ok(()),
            Some(e) => Err(e.message().to_owned()),
        });
        let apollo_validate = if *sdl {
            verdict(
                apollo_compiler::Schema::parse_and_validate(*doc, "probe.graphql").map(|_| ()).map_err(|e| e.errors),
            )
        } else {
            verdict(
                ExecutableDocument::parse_and_validate(apollo, *doc, "probe.graphql").map(|_| ()).map_err(|e| e.errors),
            )
        };
        let async_parse = if *sdl {
            verdict(async_graphql_parser::parse_schema(doc).map(|_| ()))
        } else {
            verdict(async_graphql_parser::parse_query(doc).map(|_| ()))
        };
        println!("| {feature} | {ours_parse} | {ours_validate} | {apollo_parse} | {apollo_validate} | {async_parse} |");
    }
    println!();
}
