//! Criterion timings of the HIR simplification every pattern goes through
//! before compilation (`hir_optimize`), apart from parsing.
//!
//! The simplification cases parse their patterns once, outside the
//! timing; an iteration simplifies a fresh copy of all of them.  No case
//! times dropping its results.  The cases:
//!
//! - `corpus/<name>`: every unique pattern of `corpus/<name>`.  Most are
//!   left unchanged; the others mostly lose capture groups.
//! - `parse/<name>`: parsing the same patterns, the cost the
//!   simplification adds to.
//! - `wide_alternation`: one alternation of 20,000 distinct literal
//!   branches, each written twice (Bug 85).
//! - `captured_alternation`: the same with every branch in a capture
//!   group, so that every branch is rewritten.
//! - `zero_width_run`: a run of 16 zero-width assertions, eight distinct,
//!   written 2,000 times between two literals.
//! - `nested_quantifier`: `(?:(?:X)+)*`, where `X` is an alternation of
//!   20,000 distinct literal branches, merged into `X*`.
//! - `captured_nested_alternation`: `(X)` inside 120 levels of
//!   `(…)|qNNNz`: every level loses its capture group, and its branches
//!   join those of the level around it.
//! - `concat_nested_alternation`: `(X)` inside 80 levels of `x(?:…)|qNNz`,
//!   each an alternation of two branches, rewritten for the capture group
//!   below.
//!
//! Run with: `cargo bench --bench hir_optimize`
//! One case: `cargo bench --bench hir_optimize -- 'corpus/owasp'`

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};

use rethoc_engine::{Hir, optimize_hir, parse_hir_raw};

#[path = "../src/test_corpus.rs"]
mod corpus;

const CORPORA: [&str; 3] = ["et-open", "owasp-crs", "snort-community"];

/// Distinct branches of the wide alternations.
const BRANCHES: usize = 20_000;

/// The patterns of the synthetic cases, by case name.
fn synthetic_patterns() -> Vec<(&'static str, String)> {
    let branches = |wrap: fn(String) -> String| -> String {
        let one = (0..BRANCHES).map(|i| wrap(format!("x{i:05}y")));
        let all: Vec<String> = one.clone().chain(one).collect();
        all.join("|")
    };
    let looks = [
        r"\b",
        r"\B",
        "^",
        "$",
        "(?m:^)",
        "(?m:$)",
        r"\b{start}",
        r"\b{end}",
    ];
    let run = looks.concat().repeat(2);
    let distinct: Vec<String> = (0..BRANCHES).map(|i| format!("x{i:05}y")).collect();
    // `(X)` inside `levels` levels of `wrap`.
    let nest = |levels: usize, wrap: fn(&str, usize) -> String| {
        (0..levels).fold(format!("({})", distinct.join("|")), |p, k| wrap(&p, k))
    };
    vec![
        ("wide_alternation", branches(|b| b)),
        ("captured_alternation", branches(|b| format!("({b})"))),
        ("zero_width_run", format!("x{}x", run.repeat(2_000))),
        (
            "nested_quantifier",
            format!("(?:(?:{})+)*", distinct.join("|")),
        ),
        (
            "captured_nested_alternation",
            nest(120, |p, k| format!("({p})|q{k:03}z")),
        ),
        (
            "concat_nested_alternation",
            nest(80, |p, k| format!("x(?:{p})|q{k:02}z")),
        ),
    ]
}

/// Time simplifying every HIR of `hirs`, a fresh copy per iteration.
fn bench_optimize(c: &mut Criterion, name: &str, hirs: &[Hir]) {
    let mut group = c.benchmark_group("hir_optimize");
    group.sample_size(30);
    group.throughput(Throughput::Elements(hirs.len() as u64));
    group.bench_function(name, |b| {
        b.iter_batched(
            || hirs.to_vec(),
            |hirs| hirs.into_iter().map(optimize_hir).collect::<Vec<Hir>>(),
            BatchSize::LargeInput,
        );
    });
    group.finish();
}

fn bench_corpora(c: &mut Criterion) {
    for name in CORPORA {
        let patterns = corpus::corpus_patterns(name);
        let hirs: Vec<Hir> = patterns
            .iter()
            .filter_map(|p| parse_hir_raw(p).ok())
            .collect();
        bench_optimize(c, &format!("corpus/{name}"), &hirs);

        let mut group = c.benchmark_group("hir_optimize");
        group.sample_size(30);
        group.throughput(Throughput::Elements(patterns.len() as u64));
        group.bench_function(format!("parse/{name}"), |b| {
            b.iter_with_large_drop(|| {
                patterns
                    .iter()
                    .map(|p| parse_hir_raw(p).ok())
                    .collect::<Vec<_>>()
            });
        });
        group.finish();
    }
}

fn bench_synthetic(c: &mut Criterion) {
    for (name, pattern) in synthetic_patterns() {
        let hir = parse_hir_raw(&pattern).expect("the pattern parses");
        bench_optimize(c, name, &[hir]);
    }
}

criterion_group!(benches, bench_corpora, bench_synthetic);
criterion_main!(benches);
