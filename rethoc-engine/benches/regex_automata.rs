//! Criterion timings of the rethoc engines against the engines of the
//! `regex-automata` crate, on the fixtures of `common/engine_cases.rs`.
//!
//! Each case is one regex and one haystack, given whole: `regex-automata`
//! does not stream, so rethoc gets the input as one chunk.  The engines:
//!
//! - `auto`: rethoc with its default configuration and the engine it
//!   selects (`Regex::new`);
//! - `tier0` to `tier4`, `grouped`, `sparse`, `compiled`: the NFA
//!   simulation (Tier 0, on haystacks of at most [`SIMULATION_MAX`]
//!   bytes), the DFA tiers, the grouped NFA and its sparse counting and
//!   compiled control variants, each forced when it runs the pattern
//!   (Tier 3, which automatic selection never runs, included), but for
//!   the pairs of [`UNTIMED`];
//! - `ra_meta`: `regex_automata::meta::Regex::is_match` (what `regex`'s
//!   `is_match` runs: prefilters, then a lazy DFA or another engine);
//! - `ra_hybrid`: the lazy DFA alone, an earliest forward search;
//! - `ra_dense`: the fully compiled dense DFA, an earliest forward search,
//!   when it builds within [`DENSE_LIMIT`];
//! - `ra_pikevm`: the PikeVM (an NFA simulation), on haystacks of at most
//!   [`SIMULATION_MAX`] bytes.
//!
//! Every engine reuses its memory or cache across iterations (warm).  The
//! patterns get rethoc's syntax: no Unicode, no UTF-8 requirement, `.`
//! matching `\n` (`(?s-u)`).  Every answer is checked against `regex`
//! before timing.
//!
//! Groups: `vs_automata` (the counter-free fixtures), `vs_automata_counted`
//! (the counted ones), `vs_automata_short` (64- and 1500-byte windows of
//! the counter-free text fixtures, a different window each iteration so
//! that the branch predictor cannot learn one).
//!
//! Run with: `cargo bench --bench regex_automata`
//! One case: `cargo bench --bench regex_automata -- 'aws_key_text/'`

use std::hint::black_box;
use std::time::Duration;

use criterion::measurement::WallTime;
use criterion::{BenchmarkGroup, Criterion, Throughput, criterion_group, criterion_main};
use regex_automata::dfa::{Automaton, dense};
use regex_automata::nfa::thompson;
use regex_automata::nfa::thompson::pikevm::{self, PikeVM};
use regex_automata::util::syntax;
use regex_automata::{Input, hybrid, meta};

use rethoc_engine::{AnyMatcher, GroupedNfaMode, MatcherMemory, Regex, RegexConfig};

#[path = "common/engine_cases.rs"]
mod cases;

use cases::{Case as Fixture, SHORT};

/// Size limit of a dense DFA, and of its determinization.
const DENSE_LIMIT: usize = 16 << 20;
/// Longest haystack the NFA simulations (Tier 0, the PikeVM) are timed
/// on: they are slow by design.
const SIMULATION_MAX: usize = 256 * 1024;
/// Windows per short case, taken at spread offsets.
const WINDOWS: usize = 64;
/// The counter-free fixtures over text, also timed on short windows.
const SHORT_CASES: &[&str] = &[
    "control_tier1_literal_text",
    "control_tier1_no_prefilter_text",
    "aws_key_text",
    "word_text",
    "query_text",
    "keywords_text",
    "gap_text",
];
/// Forced engines neither checked nor timed on a fixture, though they
/// run it: `a.{0,1000}c` over `a` and `b` keeps a counter live at every
/// byte, and Tiers 3 and 4, which keep its instances, scan the 1 MiB
/// stream in over a minute (13 minutes for Criterion's 10 samples).
const UNTIMED: &[(&str, Engine)] = &[
    ("control_tier2_live_counter", Engine::Tier3),
    ("control_tier2_live_counter", Engine::Tier4),
];

/// Every engine, built for one pattern.
struct Engines {
    auto: Regex,
    forced: Regex,
    /// The forced rethoc engines that run the pattern.
    forced_runs: Vec<Engine>,
    meta: meta::Regex,
    hybrid: hybrid::dfa::DFA,
    dense: Option<dense::DFA<Vec<u32>>>,
    pikevm: PikeVM,
}

#[derive(Clone, Copy, PartialEq)]
enum Engine {
    Auto,
    Tier0,
    Tier1,
    Tier2,
    Tier3,
    Tier4,
    Grouped,
    Sparse,
    Compiled,
    Meta,
    Hybrid,
    Dense,
    PikeVm,
}

impl Engine {
    const ALL: [Engine; 13] = [
        Engine::Auto,
        Engine::Tier0,
        Engine::Tier1,
        Engine::Tier2,
        Engine::Tier3,
        Engine::Tier4,
        Engine::Grouped,
        Engine::Sparse,
        Engine::Compiled,
        Engine::Meta,
        Engine::Hybrid,
        Engine::Dense,
        Engine::PikeVm,
    ];

    fn name(self) -> &'static str {
        match self {
            Engine::Auto => "auto",
            Engine::Tier0 => "tier0",
            Engine::Tier1 => "tier1",
            Engine::Tier2 => "tier2",
            Engine::Tier3 => "tier3",
            Engine::Tier4 => "tier4",
            Engine::Grouped => "grouped",
            Engine::Sparse => "sparse",
            Engine::Compiled => "compiled",
            Engine::Meta => "ra_meta",
            Engine::Hybrid => "ra_hybrid",
            Engine::Dense => "ra_dense",
            Engine::PikeVm => "ra_pikevm",
        }
    }

    /// A matcher of `regex` forced to this rethoc engine; `None` for
    /// `auto` and the `regex-automata` engines.
    fn forced<'a>(
        self,
        memory: &'a mut MatcherMemory,
        regex: &'a Regex,
    ) -> Option<Result<AnyMatcher<'a>, String>> {
        Some(match self {
            Engine::Tier0 => memory.matcher_for_tier(regex, 0),
            Engine::Tier1 => memory.matcher_for_tier(regex, 1),
            Engine::Tier2 => memory.matcher_for_tier(regex, 2),
            Engine::Tier3 => memory.matcher_for_tier(regex, 3),
            Engine::Tier4 => memory.matcher_for_tier(regex, 4),
            Engine::Grouped => memory.matcher_grouped(regex).map_err(|e| e.to_string()),
            Engine::Sparse => memory.matcher_sparse(regex).map_err(|e| e.to_string()),
            Engine::Compiled => memory.matcher_compiled(regex).map_err(|e| e.to_string()),
            Engine::Auto | Engine::Meta | Engine::Hybrid | Engine::Dense | Engine::PikeVm => {
                return None;
            }
        })
    }
}

/// Reusable per-engine search state.
struct State {
    memory: MatcherMemory,
    hybrid: hybrid::dfa::Cache,
    pikevm: pikevm::Cache,
}

fn rethoc_config(max_unroll_states: usize) -> RegexConfig {
    RegexConfig {
        grouped_nfa: GroupedNfaMode::Always,
        sparse_counting: true,
        compiled_control: true,
        tier3: true,
        max_unroll_states,
        ..RegexConfig::default()
    }
}

/// rethoc's syntax settings (`parse_hir_raw`).
fn syntax_config() -> syntax::Config {
    syntax::Config::new()
        .unicode(false)
        .utf8(false)
        .dot_matches_new_line(true)
}

fn thompson_config() -> thompson::Config {
    thompson::Config::new().utf8(false)
}

impl Engines {
    fn build(f: &Fixture) -> Self {
        let auto = Regex::new(f.pattern).expect("fixture compiles");
        let forced = Regex::with_config(f.pattern, rethoc_config(f.unroll)).expect("compiles");
        let mut memory = MatcherMemory::default();
        let forced_runs: Vec<Engine> = Engine::ALL
            .into_iter()
            .filter(|&e| !UNTIMED.contains(&(f.name, e)))
            .filter(|e| e.forced(&mut memory, &forced).is_some_and(|m| m.is_ok()))
            .collect();
        let meta = meta::Regex::builder()
            .syntax(syntax_config())
            .configure(meta::Config::new().utf8_empty(false))
            .build(f.pattern)
            .expect("meta builds");
        let hybrid = hybrid::dfa::DFA::builder()
            .syntax(syntax_config())
            .thompson(thompson_config())
            .build(f.pattern)
            .expect("lazy DFA builds");
        let dense = dense::DFA::builder()
            .syntax(syntax_config())
            .thompson(thompson_config())
            .configure(
                dense::Config::new()
                    .dfa_size_limit(Some(DENSE_LIMIT))
                    .determinize_size_limit(Some(DENSE_LIMIT)),
            )
            .build(f.pattern);
        let dense = match dense {
            Ok(dfa) => Some(dfa),
            Err(e) => {
                eprintln!("{}: dense DFA skipped: {e}", f.name);
                None
            }
        };
        let pikevm = PikeVM::builder()
            .syntax(syntax_config())
            .thompson(thompson_config())
            .build(f.pattern)
            .expect("PikeVM builds");
        eprintln!(
            "{}: auto={} forced=[{}] dense={}",
            f.name,
            auto.engine(),
            forced_runs
                .iter()
                .map(|e| e.name())
                .collect::<Vec<_>>()
                .join(" "),
            dense
                .as_ref()
                .map_or("-".to_string(), |d| format!("{} B", d.memory_usage())),
        );
        Engines {
            auto,
            forced,
            forced_runs,
            meta,
            hybrid,
            dense,
            pikevm,
        }
    }

    fn state(&self) -> State {
        State {
            memory: MatcherMemory::default(),
            hybrid: self.hybrid.create_cache(),
            pikevm: self.pikevm.create_cache(),
        }
    }

    fn runs(&self, engine: Engine, len: usize) -> bool {
        match engine {
            Engine::Auto | Engine::Meta | Engine::Hybrid => true,
            Engine::Tier0 => len <= SIMULATION_MAX && self.forced_runs.contains(&engine),
            Engine::Dense => self.dense.is_some(),
            Engine::PikeVm => len <= SIMULATION_MAX,
            _ => self.forced_runs.contains(&engine),
        }
    }

    fn is_match(&self, engine: Engine, state: &mut State, input: &[u8]) -> bool {
        let rethoc = |m: Result<AnyMatcher<'_>, String>| {
            let mut m = m.expect("checked in runs()");
            m.chunk(input);
            m.finish()
        };
        let earliest = || Input::new(input).earliest(true);
        match engine {
            Engine::Auto => rethoc(Ok(state.memory.matcher(&self.auto))),
            Engine::Meta => self.meta.is_match(input),
            Engine::Hybrid => self
                .hybrid
                .try_search_fwd(&mut state.hybrid, &earliest())
                .expect("the lazy DFA does not give up by default")
                .is_some(),
            Engine::Dense => self
                .dense
                .as_ref()
                .expect("checked in runs()")
                .try_search_fwd(&earliest())
                .expect("no quit bytes")
                .is_some(),
            Engine::PikeVm => self.pikevm.is_match(&mut state.pikevm, input),
            _ => rethoc(
                engine
                    .forced(&mut state.memory, &self.forced)
                    .expect("a rethoc engine"),
            ),
        }
    }

    /// Check every engine against `regex` on `input`.
    fn check(&self, f: &Fixture, oracle: &regex::bytes::Regex, input: &[u8]) {
        let expected = oracle.is_match(input);
        let mut state = self.state();
        for engine in Engine::ALL {
            if self.runs(engine, input.len()) {
                assert_eq!(
                    self.is_match(engine, &mut state, input),
                    expected,
                    "{} on {} bytes: {}",
                    f.name,
                    input.len(),
                    engine.name()
                );
            }
        }
    }
}

fn group<'a>(c: &'a mut Criterion, name: &str) -> BenchmarkGroup<'a, WallTime> {
    let mut group = c.benchmark_group(name);
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(1));
    group
}

fn whole(c: &mut Criterion, group_name: &str, fixtures: &[(Fixture, Engines)]) {
    let mut group = group(c, group_name);
    for (f, engines) in fixtures {
        group.throughput(Throughput::Bytes(f.input.len() as u64));
        for engine in Engine::ALL {
            if !engines.runs(engine, f.input.len()) {
                continue;
            }
            group.bench_function(format!("{}/{}", f.name, engine.name()), |b| {
                let mut state = engines.state();
                engines.is_match(engine, &mut state, &f.input);
                b.iter(|| black_box(engines.is_match(engine, &mut state, black_box(&f.input))))
            });
        }
    }
    group.finish();
}

fn benchmarks(c: &mut Criterion) {
    let build = |fixtures: Vec<Fixture>| -> Vec<(Fixture, Engines)> {
        fixtures
            .into_iter()
            .map(|f| {
                let engines = Engines::build(&f);
                let oracle = regex::bytes::Regex::new(&format!("(?s-u){}", f.pattern))
                    .expect("regex parses the fixture");
                engines.check(&f, &oracle, &f.input);
                for size in SHORT {
                    engines.check(&f, &oracle, &f.input[..size]);
                }
                (f, engines)
            })
            .collect()
    };
    let plain = build(cases::counter_free());
    let counted = build(cases::counted());

    whole(c, "vs_automata", &plain);
    whole(c, "vs_automata_counted", &counted);

    // Short haystacks, where per-call costs show.  Each iteration takes
    // the next of `WINDOWS` windows spread over the stream.
    let mut group = group(c, "vs_automata_short");
    for (f, engines) in plain.iter().filter(|(f, _)| SHORT_CASES.contains(&f.name)) {
        for size in SHORT {
            let step = (f.input.len() - size) / WINDOWS;
            let windows: Vec<&[u8]> = (0..WINDOWS)
                .map(|i| &f.input[i * step..i * step + size])
                .collect();
            group.throughput(Throughput::Bytes(size as u64));
            for engine in Engine::ALL {
                if !engines.runs(engine, size) {
                    continue;
                }
                group.bench_function(format!("{}/{size}/{}", f.name, engine.name()), |b| {
                    let mut state = engines.state();
                    for w in &windows {
                        engines.is_match(engine, &mut state, w);
                    }
                    let mut i = 0;
                    b.iter(|| {
                        i = (i + 1) % WINDOWS;
                        black_box(engines.is_match(engine, &mut state, black_box(windows[i])))
                    })
                });
            }
        }
    }
    group.finish();
}

criterion_group!(benches, benchmarks);
criterion_main!(benches);
