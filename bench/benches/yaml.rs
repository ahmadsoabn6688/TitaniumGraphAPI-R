//! YAML parse speed: the gateway's reader against serde-saphyr, saphyr and
//! yaml-rust2, and the whole `Config::parse`.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use gqlgate_bench::yaml::{inputs, set_env};
use gqlgate_config::bench_internals::parse_first_document;
use saphyr::LoadableYamlNode;

fn parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("yaml_parse");
    for (name, text) in inputs() {
        group.throughput(Throughput::Bytes(text.len() as u64));
        // The node tree Config::parse decodes from (scanner, parser, tags).
        group.bench_with_input(BenchmarkId::new("ours (node tree)", name), &text, |b, t| {
            b.iter(|| parse_first_document(black_box(t.as_bytes())).expect("parses"))
        });
        group.bench_with_input(BenchmarkId::new("serde-saphyr (serde_json::Value)", name), &text, |b, t| {
            b.iter(|| serde_saphyr::from_str::<serde_json::Value>(black_box(t)).expect("parses"))
        });
        group.bench_with_input(BenchmarkId::new("saphyr (DOM)", name), &text, |b, t| {
            b.iter(|| saphyr::Yaml::load_from_str(black_box(t)).expect("parses"))
        });
        group.bench_with_input(BenchmarkId::new("yaml-rust2 (DOM)", name), &text, |b, t| {
            b.iter(|| yaml_rust2::YamlLoader::load_from_str(black_box(t)).expect("parses"))
        });
    }
    group.finish();

    // Env expansion, the typed decode with every yaml.v3 check, defaults and
    // validation: what the gateway runs on startup and on every hot reload.
    let mut group = c.benchmark_group("config_parse");
    for (name, text) in inputs() {
        group.throughput(Throughput::Bytes(text.len() as u64));
        group.bench_with_input(BenchmarkId::new("Config::parse", name), &text, |b, t| {
            b.iter(|| gqlgate_config::Config::parse(black_box(t)).expect("valid config"))
        });
    }
    group.finish();
}

fn setup() -> Criterion {
    set_env();
    Criterion::default()
}

criterion_group! {
    name = benches;
    config = setup();
    targets = parse
}
criterion_main!(benches);
