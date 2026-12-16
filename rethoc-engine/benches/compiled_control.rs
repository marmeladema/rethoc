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
//! `compiled_control_build` group.  The `compiled_control_counted` group
//! runs the counted fixtures of `reengage` with the engine selected by
//! default (`auto`), the grouped NFA and the variant, in 16 KiB chunks;
//! the cases of [`CHUNKED_COUNTED`] also in 16-byte chunks, with `auto`
//! and the variant.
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
const CHUNKED: &[&str] = &[
    "literal_sparse",
    "no_prefilter",
    "word",
    "aws_key_text",
    "keywords_text",
];

/// Lengths of the streams of the `compiled_control_short` group.
const SHORT: [usize; 2] = [64, 1500];

/// Counted cases also timed in 16-byte chunks, where the cost of a call
/// shows: a gap over text, with a scan state beside the register states.
const CHUNKED_COUNTED: &[&str] = &["tier2_gap_text"];

/// The key pattern the plan starts from: a long unrolled run.
const AWS_KEY: &str = "((?:ASIA|AKIA|AROA|AIDA)([A-Z0-7]{16}))";

/// A bounded gap, compiled with its count unrolled.
const GAP: &str = "foo.{0,100}bar";

/// A literal between word boundaries: its start states share a scan.
const WORD: &str = r"\bfoobar\b";

/// A parameter of a query: two scan states of their own, the start
/// state's for `?`, then one for the `&` after it.
const QUERY: &str = r"\?[^&]*&admin=";

/// Keywords, as CRS lists them: their first bytes are too many for a scan
/// state to look for, so none scans.  The suffix keeps them from matching
/// the text.
const KEYWORDS: &str = "(?i)(?:get|post|head|options|connect|copy|delete|trace|patch)xyz";

/// [`GAP`] after a word boundary: shared scans and registers.
const WORD_GAP: &str = r"\bfoo.{0,100}bar";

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
        // Every engine in chunks of every size timed, and on the prefixes
        // of the short streams.
        for engine in [Engine::Tier1, Engine::Grouped, Engine::Compiled] {
            for chunk in [1, 16, 1500, 16 * 1024, usize::MAX] {
                assert_eq!(
                    scan(engine, &mut memory, &regex, &input, chunk),
                    expected,
                    "{name} in chunks of {chunk}"
                );
            }
            for size in SHORT {
                let prefix = &input[..size];
                assert_eq!(
                    scan(engine, &mut memory, &regex, prefix, size),
                    scan(Engine::Tier1, &mut memory, &regex, prefix, size),
                    "{name} on {size} bytes"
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
    // Scans shared by several states, without registers: the two start
    // states of a word boundary, over text.  (The stream's loop comes in
    // four kinds, with register states or without and with shared scans
    // or without; `control_tier1_no_prefilter_text` is of this kind too.
    // A plan with one scan state, not shared, runs the loop of its kind
    // with the search built in, without register states or with: the
    // literal fixtures here, `tier2_gap_text` among the counted ones.)
    let text = (reengage::Case::named("control_tier1_literal_text").haystack)(TEXT_SIZE);
    add("word_text", WORD, 32, text);
    // Two scan states, neither shared, without registers, over text: the
    // loop of the kind with neither, its two searches taking turns.
    let text = (reengage::Case::named("control_tier1_literal_text").haystack)(TEXT_SIZE);
    add("query_text", QUERY, 32, text);
    // No scan state, without registers, over text: every byte a table
    // step.  (Tier 1 has a `memclass` prefilter for the first bytes.)
    let text = (reengage::Case::named("control_tier1_literal_text").haystack)(TEXT_SIZE);
    add("keywords_text", KEYWORDS, 32, text);
    // Two inputs that the rules for pausing a scan must not get wrong.
    // Lines of one width near the length of a pause: the byte looked for
    // comes right after each pause, and the next is a line away.
    let mut lines = b"x\n".repeat(8);
    lines.extend(
        [&[b'x'; 131][..], b"\n"]
            .concat()
            .iter()
            .copied()
            .cycle()
            .take(TEXT_SIZE),
    );
    add("lines_132", "(?m)^foo", 32, lines);
    // Two scan states that alternate, each finding its byte a few bytes
    // on: neither scan pays, though one of them is not close.
    let input = b"1aaaa.a".iter().copied().cycle().take(TEXT_SIZE).collect();
    add("scans_alternate", r"\d+\.\d+", 32, input);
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
        for size in SHORT {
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

    // Counted plans (milestone C5): the re-engagement fixtures of the
    // counting tiers, with the engine selected by default, the grouped
    // NFA and the compiled control variant.
    let mut group = c.benchmark_group("compiled_control_counted");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(1));
    let mut cases: Vec<(&str, &str, Vec<u8>)> = reengage::CASES
        .iter()
        .filter(|c| c.tier >= 2)
        .map(|c| (c.name, c.pattern, (c.haystack)(TEXT_SIZE / c.shrink)))
        .collect();
    // A gap entered every 150 bytes and never left by `bar`: with plain
    // bytes in it, and with bytes that could start `bar` or `foo`.
    for (name, filler) in [
        ("gap_entered", &b"x"[..]),
        ("gap_entered_near", b"xxxxxxbxxxxf"),
    ] {
        let mut entered = b"foo".to_vec();
        entered.extend(filler.iter().copied().cycle().take(147));
        let input = entered.iter().copied().cycle().take(TEXT_SIZE).collect();
        cases.push((name, GAP, input));
    }
    // The same with a minimum, where a row keeps several counts.
    for (name, filler) in [
        ("gap_min_entered", &b"x"[..]),
        ("gap_min_entered_near", b"xxxxxxbxxxxf"),
    ] {
        let mut entered = b"foo".to_vec();
        entered.extend(filler.iter().copied().cycle().take(147));
        let input = entered.iter().copied().cycle().take(TEXT_SIZE).collect();
        cases.push((name, "foo.{10,100}bar", input));
    }
    // Register states and shared scans in one plan (the other counted
    // fixtures have registers only, but for
    // `tier2_word_boundary_gap_once`, which has one candidate): over
    // text, and with the gap entered every 150 bytes.
    let text = (reengage::Case::named("control_tier1_literal_text").haystack)(TEXT_SIZE);
    cases.push(("word_gap_text", WORD_GAP, text));
    for (name, filler) in [
        ("word_gap_entered", &b"x"[..]),
        ("word_gap_entered_near", b"xxxxxxbxxxxf"),
    ] {
        let mut entered = b" foo".to_vec();
        entered.extend(filler.iter().copied().cycle().take(146));
        let input = entered.iter().copied().cycle().take(TEXT_SIZE).collect();
        cases.push((name, WORD_GAP, input));
    }
    for (name, pattern, input) in &cases {
        let (name, pattern) = (*name, *pattern);
        let auto = Regex::new(pattern).expect("fixture compiles");
        let forced = Regex::with_config(pattern, config(32)).expect("fixture compiles");
        let admitted = forced.compiled_control_admission();
        eprintln!(
            "{}: auto={} compiled control: {}",
            name,
            auto.engine(),
            forced.info().compiled_control.expect("requested")
        );
        let chunk = 16 * 1024;
        let mut memory = MatcherMemory::default();
        let expected = {
            let mut m = memory.matcher(&auto);
            input.chunks(chunk).for_each(|bytes| m.chunk(bytes));
            m.finish()
        };
        group.throughput(Throughput::Bytes(input.len() as u64));
        // The 16 KiB cases keep their names without a size.
        let mut sizes = vec![("", chunk)];
        if CHUNKED_COUNTED.contains(&name) {
            sizes.push(("16/", 16));
        }
        for &(label, size) in &sizes {
            let mut m = memory.matcher(&auto);
            input.chunks(size).for_each(|bytes| m.chunk(bytes));
            assert_eq!(m.finish(), expected, "{name} in chunks of {size}");
            group.bench_function(format!("{name}/{label}auto"), |b| {
                b.iter(|| {
                    let mut m = memory.matcher(&auto);
                    black_box(&input)
                        .chunks(size)
                        .for_each(|bytes| m.chunk(bytes));
                    black_box(m.finish())
                })
            });
        }
        for (engine_name, engine) in [("grouped", Engine::Grouped), ("compiled", Engine::Compiled)]
        {
            if matches!(engine, Engine::Compiled) && admitted.is_err() {
                continue;
            }
            for size in std::iter::once(1).chain(sizes.iter().map(|&(_, size)| size)) {
                assert_eq!(
                    scan(engine, &mut memory, &forced, input, size),
                    expected,
                    "{name} in chunks of {size}"
                );
            }
            for &(label, size) in &sizes {
                if size != chunk && matches!(engine, Engine::Grouped) {
                    continue;
                }
                group.bench_function(format!("{name}/{label}{engine_name}"), |b| {
                    b.iter(|| black_box(scan(engine, &mut memory, &forced, black_box(input), size)))
                });
            }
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
