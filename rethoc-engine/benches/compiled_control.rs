//! Criterion timings of the experimental compiled control variant
//! (`plans/compiled-control.md`, milestone C3) against Tier 1 and the
//! grouped NFA, on counter-free fixtures.
//!
//! Each case is one regex, compiled once with every engine analysed, and
//! one stream.  The engines:
//!
//! - `tier1_warm`: Tier 1 with the DFA cache left by an earlier stream;
//! - `tier1_cold`: Tier 1 on fresh memory, as the first stream of a regex;
//! - `grouped`: the grouped NFA forced;
//! - `compiled`: the compiled control variant forced.
//!
//! Every case is fed in 16 KiB chunks; the cases of [`CHUNKED`] also in
//! chunks of 1, 16 and 1500 bytes and whole.  Results are checked against
//! each other before timing.  Building the table is timed apart, in the
//! `compiled_control_build` group.
//!
//! Run with: `cargo bench --bench compiled_control`
//! One case: `cargo bench --bench compiled_control -- 'word/'`

use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};

use rethoc_engine::{AnyMatcher, GroupedNfaMode, MatcherMemory, Regex, RegexConfig};

#[expect(dead_code, reason = "only the fixtures' patterns and streams are used")]
#[path = "common/assertion_cases.rs"]
mod assertion;
#[expect(dead_code, reason = "only the fixtures' patterns and streams are used")]
#[path = "common/reengage_cases.rs"]
mod reengage;

/// Stream length of the assertion fixtures, as in `tier1_assertions`.
const ASSERTION_SIZE: usize = 256 * 1024;
/// Stream length of the text fixtures.
const TEXT_SIZE: usize = 1024 * 1024;

/// Cases timed at every chunk size.
const CHUNKED: &[&str] = &["literal_sparse", "no_prefilter", "word", "aws_key_text"];

/// The key pattern the plan starts from: a long unrolled run.
const AWS_KEY: &str = "((?:ASIA|AKIA|AROA|AIDA)([A-Z0-7]{16}))";

/// A bounded gap, compiled with its count unrolled.
const GAP: &str = "foo.{0,100}bar";

struct Fixture {
    name: String,
    regex: Regex,
    input: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Engine {
    Tier1,
    Grouped,
    Compiled,
}

fn matcher<'a>(engine: Engine, memory: &'a mut MatcherMemory, regex: &'a Regex) -> AnyMatcher<'a> {
    match engine {
        Engine::Tier1 => memory.matcher_for_tier(regex, 1).expect("Tier 1 runs it"),
        Engine::Grouped => memory.matcher_grouped(regex).expect("admitted"),
        Engine::Compiled => memory.matcher_compiled(regex).expect("admitted"),
    }
}

fn scan(
    engine: Engine,
    memory: &mut MatcherMemory,
    regex: &Regex,
    input: &[u8],
    chunk: usize,
) -> bool {
    let mut m = matcher(engine, memory, regex);
    for bytes in input.chunks(chunk) {
        m.chunk(bytes);
    }
    m.finish()
}

fn config(max_unroll_states: usize) -> RegexConfig {
    RegexConfig {
        grouped_nfa: GroupedNfaMode::Always,
        compiled_control: true,
        max_unroll_states,
        ..RegexConfig::default()
    }
}

fn fixtures() -> Vec<Fixture> {
    let mut all = Vec::new();
    let mut add = |name: &str, pattern: &str, unroll: usize, input: Vec<u8>| {
        let regex = Regex::with_config(pattern, config(unroll)).expect("fixture compiles");
        regex
            .compiled_control_admission()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut memory = MatcherMemory::default();
        let expected = scan(Engine::Tier1, &mut memory, &regex, &input, 16 * 1024);
        for engine in [Engine::Grouped, Engine::Compiled] {
            for chunk in [1, 16 * 1024] {
                assert_eq!(
                    scan(engine, &mut memory, &regex, &input, chunk),
                    expected,
                    "{name}"
                );
            }
        }
        all.push(Fixture {
            name: name.to_string(),
            regex,
            input,
        });
    };
    for case in assertion::CASES.iter().filter(|c| c.tier == 1) {
        let mut input: Vec<u8> = case
            .repeat
            .iter()
            .copied()
            .cycle()
            .take(ASSERTION_SIZE)
            .collect();
        input.extend_from_slice(case.tail);
        add(case.name, case.pattern, 32, input);
    }
    for name in [
        "control_tier1_literal_text",
        "control_tier1_no_prefilter_text",
    ] {
        let case = reengage::Case::named(name);
        add(name, case.pattern, 32, (case.haystack)(TEXT_SIZE));
    }
    let text = (reengage::Case::named("control_tier1_literal_text").haystack)(TEXT_SIZE);
    add("aws_key_text", AWS_KEY, 32, text);
    // A counted gap unrolled: over text, where it is seldom entered, and
    // over an input that enters it every 150 bytes and never leaves it by
    // `bar`.
    let text = (reengage::Case::named("control_tier1_literal_text").haystack)(TEXT_SIZE);
    add("gap_text", GAP, 4096, text);
    let mut entered = b"foo".to_vec();
    entered.resize(150, b'x');
    let input: Vec<u8> = entered.iter().copied().cycle().take(TEXT_SIZE).collect();
    add("gap_entered", GAP, 4096, input);
    all
}

fn benchmarks(c: &mut Criterion) {
    let fixtures = fixtures();
    let mut group = c.benchmark_group("compiled_control");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(1));
    for f in &fixtures {
        let info = f.regex.info();
        eprintln!(
            "{}: auto={} compiled control: {}",
            f.name,
            f.regex.engine(),
            info.compiled_control.expect("requested")
        );
        let mut chunks = vec![("16k", 16 * 1024)];
        if CHUNKED.contains(&f.name.as_str()) {
            chunks.extend([("1", 1), ("16", 16), ("1500", 1500), ("whole", usize::MAX)]);
        }
        group.throughput(Throughput::Bytes(f.input.len() as u64));
        for (label, chunk) in chunks {
            let chunk = chunk.min(f.input.len());
            for (engine_name, engine) in [
                ("tier1_warm", Engine::Tier1),
                ("grouped", Engine::Grouped),
                ("compiled", Engine::Compiled),
            ] {
                group.bench_function(format!("{}/{label}/{engine_name}", f.name), |b| {
                    let mut memory = MatcherMemory::default();
                    scan(engine, &mut memory, &f.regex, &f.input, chunk);
                    b.iter(|| {
                        black_box(scan(
                            engine,
                            &mut memory,
                            &f.regex,
                            black_box(&f.input),
                            chunk,
                        ))
                    })
                });
            }
            group.bench_function(format!("{}/{label}/tier1_cold", f.name), |b| {
                b.iter(|| {
                    let mut memory = MatcherMemory::default();
                    black_box(scan(
                        Engine::Tier1,
                        &mut memory,
                        &f.regex,
                        black_box(&f.input),
                        chunk,
                    ))
                })
            });
        }
    }
    group.finish();

    // Short streams: where a cold cache is the whole cost.
    let mut group = c.benchmark_group("compiled_control_short");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(1));
    for f in &fixtures {
        for size in [64usize, 1500] {
            let input = &f.input[..size];
            group.throughput(Throughput::Bytes(size as u64));
            for (engine_name, engine) in [
                ("tier1_warm", Engine::Tier1),
                ("compiled", Engine::Compiled),
            ] {
                group.bench_function(format!("{}/{size}/{engine_name}", f.name), |b| {
                    let mut memory = MatcherMemory::default();
                    scan(engine, &mut memory, &f.regex, input, size);
                    b.iter(|| {
                        black_box(scan(engine, &mut memory, &f.regex, black_box(input), size))
                    })
                });
            }
            group.bench_function(format!("{}/{size}/tier1_cold", f.name), |b| {
                b.iter(|| {
                    let mut memory = MatcherMemory::default();
                    black_box(scan(
                        Engine::Tier1,
                        &mut memory,
                        &f.regex,
                        black_box(input),
                        size,
                    ))
                })
            });
        }
    }
    group.finish();

    // Compilation with and without the table.
    let mut group = c.benchmark_group("compiled_control_build");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(1));
    for (name, pattern, unroll) in [
        ("word", r"\bfoo\b", 32),
        ("aws_key", AWS_KEY, 32),
        ("gap", GAP, 4096),
    ] {
        for (label, compiled_control) in [("without", false), ("with", true)] {
            let config = RegexConfig {
                compiled_control,
                ..config(unroll)
            };
            group.bench_function(format!("{name}/{label}"), |b| {
                b.iter(|| black_box(Regex::with_config(pattern, config.clone()).unwrap()))
            });
        }
    }
    group.finish();
}

criterion_group!(benches, benchmarks);
criterion_main!(benches);
