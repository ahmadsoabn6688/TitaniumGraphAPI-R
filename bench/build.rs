//! Takes the validation conformance cases from the engine's own tests
//! (graphql-go's rules_*_test.go), so the bench runs exactly the cases the
//! engine is tested with instead of a copy that can drift.

use std::path::Path;

fn main() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/graphql/src/validation/tests/cases.rs");
    println!("cargo:rerun-if-changed={}", src.display());
    let text = std::fs::read_to_string(&src).unwrap_or_else(|e| panic!("read {}: {e}", src.display()));
    // Inner doc comments and the `use` of the engine's private `Rule` cannot
    // be `include!`d; `gqlgate_bench::cases` declares its own `Rule`.
    let body: String = text
        .lines()
        .filter(|line| !line.starts_with("//!") && !line.starts_with("use super::Rule"))
        .map(|line| format!("{line}\n"))
        .collect();
    let out = Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("cases.rs");
    std::fs::write(&out, body).unwrap_or_else(|e| panic!("write {}: {e}", out.display()));
}
