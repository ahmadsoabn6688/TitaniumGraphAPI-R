//! GraphQL parse and validation speed: the gateway's engine against
//! apollo-parser / apollo-compiler and async-graphql-parser.

use std::hint::black_box;

use apollo_compiler::ExecutableDocument;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use gqlgate_bench::graphql::{HARNESS_SDL, apollo_schema, harness, parse_documents, validate_documents};

fn parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("graphql_parse");
    for (name, doc) in parse_documents() {
        group.throughput(Throughput::Bytes(doc.len() as u64));
        group.bench_with_input(BenchmarkId::new("ours", name), &doc, |b, doc| {
            b.iter(|| gqlgate_graphql::parse(black_box(doc)).expect("parses"))
        });
        group.bench_with_input(BenchmarkId::new("apollo-parser", name), &doc, |b, doc| {
            b.iter(|| {
                let cst = apollo_parser::Parser::new(black_box(doc)).parse();
                assert_eq!(cst.errors().len(), 0);
                cst
            })
        });
        group.bench_with_input(BenchmarkId::new("async-graphql-parser", name), &doc, |b, doc| {
            b.iter(|| async_graphql_parser::parse_query(black_box(doc)).expect("parses"))
        });
    }
    group.finish();
}

fn validate(c: &mut Criterion) {
    let ours_schema = harness();
    let apollo = apollo_schema(HARNESS_SDL);

    // Validation alone, on an already parsed document. apollo-compiler's
    // `validate` consumes the document, so each iteration gets a clone made
    // outside the timing.
    let mut group = c.benchmark_group("graphql_validate");
    for (name, doc) in validate_documents() {
        group.throughput(Throughput::Bytes(doc.len() as u64));
        let ours_doc = gqlgate_graphql::parse(&doc).expect("parses");
        assert!(gqlgate_graphql::validate(&ours_schema, &ours_doc).is_empty(), "{name} is valid");
        group.bench_with_input(BenchmarkId::new("ours", name), &ours_doc, |b, d| {
            b.iter(|| {
                let errors = gqlgate_graphql::validate(&ours_schema, black_box(d));
                assert!(errors.is_empty());
                errors
            })
        });
        let apollo_doc = ExecutableDocument::parse(&apollo, doc.as_str(), "doc.graphql").expect("parses");
        group.bench_with_input(BenchmarkId::new("apollo-compiler", name), &apollo_doc, |b, d| {
            b.iter_batched(|| d.clone(), |d| d.validate(&apollo).expect("valid"), BatchSize::SmallInput)
        });
    }
    group.finish();

    // What a server does per request: source text to a validated document.
    let mut group = c.benchmark_group("graphql_parse_and_validate");
    for (name, doc) in validate_documents() {
        group.throughput(Throughput::Bytes(doc.len() as u64));
        group.bench_with_input(BenchmarkId::new("ours", name), &doc, |b, doc| {
            b.iter(|| {
                let d = gqlgate_graphql::parse(black_box(doc)).expect("parses");
                assert!(gqlgate_graphql::validate(&ours_schema, &d).is_empty());
                d
            })
        });
        group.bench_with_input(BenchmarkId::new("apollo-compiler", name), &doc, |b, doc| {
            b.iter(|| {
                ExecutableDocument::parse_and_validate(&apollo, black_box(doc.as_str()), "doc.graphql").expect("valid")
            })
        });
    }
    group.finish();
}

criterion_group!(benches, parse, validate);
criterion_main!(benches);
