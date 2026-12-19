//! Tests of the compiled control variant: the construction against its
//! limits and an independent minimiser, and match results against the
//! `regex` crate and the exact grouped stream.

use std::collections::BTreeSet;

use super::compiled::{
    CompiledControlError, CompiledLimits, CompiledRejection, CompiledStream, NO_STEP, build,
    explore, minimise, minimise_from, refine, refine_by_sets,
};
use super::tests::Rng;
use super::{GroupedScratch, GroupedStream};
use crate::{AssertEval, AssertKind, GroupedNfaMode, MatcherMemory, Regex, RegexConfig};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn compile_with(pattern: &str, config: RegexConfig) -> Regex {
    Regex::with_config(
        pattern,
        RegexConfig {
            grouped_nfa: GroupedNfaMode::Always,
            compiled_control: true,
            ..config
        },
    )
    .unwrap_or_else(|e| panic!("`{pattern}` should compile: {e}"))
}

fn compile(pattern: &str) -> Regex {
    compile_with(pattern, RegexConfig::default())
}

fn oracle(pattern: &str) -> regex::bytes::Regex {
    regex::bytes::RegexBuilder::new(pattern)
        .unicode(false)
        .dot_matches_new_line(true)
        .build()
        .unwrap_or_else(|e| panic!("`{pattern}` should compile in the oracle: {e}"))
}

/// The table of `re` under `limits`.
fn build_with(
    re: &Regex,
    limits: &CompiledLimits,
) -> Result<Box<super::compiled::CompiledPlan>, CompiledRejection> {
    build(
        &re.states,
        &re.classes,
        &re.byte_tables,
        re.grouped_plan_or_rejection().expect("analysed"),
        limits,
    )
}

/// The counted construction of `re` under `limits`, and the work it did.
fn build_counting_work(
    re: &Regex,
    limits: &CompiledLimits,
) -> (
    Result<super::compiled::CompiledPlan, CompiledRejection>,
    u64,
) {
    super::compiled::build_counting_work(
        &re.states,
        &re.classes,
        &re.byte_tables,
        re.grouped_plan().expect("admitted"),
        limits,
    )
}

/// The limits with every register a row of counts, as the grouped stream
/// keeps them.
fn rows_only() -> CompiledLimits {
    CompiledLimits {
        integers: false,
        ..CompiledLimits::DEFAULT
    }
}

/// `plan` and `rows`, the same plan with every register a row of counts,
/// go through the same states on `input` and answer `expected`: byte by
/// byte and in one chunk.
fn check_against_rows(
    plan: &super::compiled::CompiledPlan,
    rows: &super::compiled::CompiledPlan,
    input: &[u8],
    expected: bool,
    label: &str,
) {
    let (mut a, mut b) = (CompiledStream::on(plan), CompiledStream::on(rows));
    for (at, &byte) in input.iter().enumerate() {
        a.chunk_on(plan, &[byte]);
        b.chunk_on(rows, &[byte]);
        assert_eq!(
            a.parts().0,
            b.parts().0,
            "{label}: after {:?}",
            &input[..=at]
        );
    }
    assert_eq!(a.finish_on(plan), expected, "{label}: {input:?}");
    assert_eq!(b.finish_on(rows), expected, "{label}: {input:?}, rows");
    // In one chunk: the state and the registers of the stream fed byte
    // by byte, unless it has matched or cannot (nothing is kept then).
    let stepped = |plan: &super::compiled::CompiledPlan| {
        let mut s = CompiledStream::on(plan);
        for &byte in input {
            s.chunk_on(plan, &[byte]);
        }
        s
    };
    let (mut a, mut b) = (CompiledStream::on(plan), CompiledStream::on(rows));
    a.chunk_on(plan, input);
    b.chunk_on(rows, input);
    for (whole, plan) in [(&a, plan), (&b, rows)] {
        let stepped = stepped(plan);
        if stepped.parts().0 > 1 {
            assert_eq!(whole.parts(), stepped.parts(), "{label}: {input:?} whole");
        }
    }
    assert_eq!(a.parts().0, b.parts().0, "{label}: {input:?} whole");
    assert_eq!(a.finish_on(plan), expected, "{label}: {input:?} whole");
    assert_eq!(
        b.finish_on(rows),
        expected,
        "{label}: {input:?} whole, rows"
    );
}

/// The limits without subsumption.
fn unpruned() -> CompiledLimits {
    CompiledLimits {
        max_sim_work: 0,
        ..CompiledLimits::DEFAULT
    }
}

/// Subsumption changes which raw sets are explored and nothing else: the
/// table of `re` is the one built without it (minimal, and numbered in the
/// order of a walk from the start, so equal and not merely alike).
fn check_pruning(re: &Regex, label: &str) {
    let pruned = re.compiled_plan().expect("admitted");
    let Ok(plain) = build_with(re, &unpruned()) else {
        // Admitted thanks to the pruning only.
        return;
    };
    if pruned.actions() != 0 || plain.actions() != 0 {
        // States with registers are merged, not minimised: the tables
        // need not be the same, only the answers (checked elsewhere).
        return;
    }
    assert!(
        pruned.same_table(&plain),
        "{label}: subsumption changed the table\n{pruned}\n{plain}"
    );
}

/// Every string over `alphabet` of at most `max_len` bytes.
fn all_strings(alphabet: &[u8], max_len: usize) -> Vec<Vec<u8>> {
    let mut all = vec![Vec::new()];
    let mut from = 0;
    for _ in 0..max_len {
        let end = all.len();
        for i in from..end {
            for &b in alphabet {
                let mut s = all[i].clone();
                s.push(b);
                all.push(s);
            }
        }
        from = end;
    }
    all
}

/// Feed `parts` to a compiled control stream and to an exact grouped
/// stream.  After every part, a match the grouped stream has found is one
/// the compiled stream has found; when the compiled stream first reports a
/// match, the input so far matches; the result is `expected`.
fn run_chunks(
    re: &Regex,
    oracle: &regex::bytes::Regex,
    parts: &[&[u8]],
    expected: bool,
    label: &str,
) {
    let mut scratch = GroupedScratch::new();
    let mut grouped = GroupedStream::new(re, &mut scratch).expect("admitted with the variant");
    let mut stream = CompiledStream::new(re).expect("admitted");
    let mut fed = 0;
    let mut matched = false;
    let mut check = |stream: &CompiledStream, grouped: &GroupedStream, fed: usize| {
        assert!(
            stream.ismatch() || !grouped.ismatch(),
            "{label}: the grouped stream has matched after {fed} bytes, not this one"
        );
        if stream.ismatch() && !matched {
            matched = true;
            let all: Vec<u8> = parts.concat();
            assert!(
                oracle.is_match(&all[..fed]),
                "{label}: matched after {fed} bytes, which do not match"
            );
        }
    };
    check(&stream, &grouped, fed);
    for part in parts {
        stream.chunk(re, part);
        grouped.chunk(re, &mut scratch, part);
        fed += part.len();
        check(&stream, &grouped, fed);
    }
    assert_eq!(stream.finish(re), expected, "{label}");
    assert_eq!(stream.ismatch(), expected, "{label}: ismatch after finish");
    assert_eq!(
        grouped.finish(re, &mut scratch),
        expected,
        "{label}: the grouped stream"
    );
}

/// Whole, bytewise, and a random partition with empty chunks.
fn check_input(re: &Regex, oracle: &regex::bytes::Regex, input: &[u8], seed: u64, label: &str) {
    let expected = oracle.is_match(input);
    run_chunks(
        re,
        oracle,
        &[input],
        expected,
        &format!("{label} whole {input:?}"),
    );
    let bytes: Vec<&[u8]> = input.chunks(1).collect();
    run_chunks(
        re,
        oracle,
        &bytes,
        expected,
        &format!("{label} bytewise {input:?}"),
    );
    let mut rng = Rng(seed | 1);
    let mut parts: Vec<&[u8]> = vec![&[]];
    let mut i = 0;
    while i < input.len() {
        let end = (i + 1 + rng.below(4)).min(input.len());
        parts.push(&input[i..end]);
        if rng.below(3) == 0 {
            parts.push(&[]);
        }
        i = end;
    }
    run_chunks(
        re,
        oracle,
        &parts,
        expected,
        &format!("{label} chunked {input:?}"),
    );
}

/// Feed `input` whole and bytewise to the compiled control stream only.
fn check_compiled_only(re: &Regex, expected: bool, input: &[u8], label: &str) {
    let mut s = CompiledStream::new(re).expect("admitted");
    s.chunk(re, input);
    assert_eq!(s.finish(re), expected, "{label} whole {input:?}");
    s.reset(re);
    for b in input.chunks(1) {
        s.chunk(re, b);
    }
    assert_eq!(s.finish(re), expected, "{label} bytewise {input:?}");
}

/// The compiled control part of a `match_tests!` entry, for one of its
/// builds (`re`, compiled with `config`): compile the same configuration
/// with the option; when admitted, check that the NFA is the one the other
/// engines ran on, then run the listed inputs (against the oracle and the
/// exact grouped stream, with chunk splits) and the generated ones
/// (against the oracle).  Returns whether the build was admitted.
pub(crate) fn check_match_test_build(
    pattern: &str,
    config: &RegexConfig,
    re: &Regex,
    oracle: &regex::bytes::Regex,
    inputs: &[(&str, bool)],
    generated: &[Vec<u8>],
    label: &str,
) -> bool {
    let compiled = compile_with(pattern, config.clone());
    if compiled.compiled_plan().is_err() {
        return false;
    }
    assert_eq!(
        format!("{:?}", compiled.states),
        format!("{:?}", re.states),
        "`{pattern}` ({label}): the compiled control option changed the NFA"
    );
    let label = format!("`{pattern}` ({label}) compiled control");
    check_pruning(&compiled, &label);
    for (k, &(input, _)) in inputs.iter().enumerate() {
        check_input(&compiled, oracle, input.as_bytes(), k as u64, &label);
    }
    for input in generated {
        check_compiled_only(&compiled, oracle.is_match(input), input, &label);
    }
    true
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

/// Patterns and an alphabet that reaches their branches.
const PATTERNS: &[(&str, &[u8])] = &[
    ("abc", b"abc"),
    ("a|bc|", b"abc"),
    ("^abc", b"abc"),
    ("abc$", b"abc"),
    ("^abc$", b"abc"),
    ("^$", b"a\n"),
    ("a*b+c?", b"abc"),
    ("(?:ab|ac)*d", b"abcd"),
    ("a.c", b"abc\n"),
    ("[ab]{3}c", b"abc"),
    ("[ab]{1,3}c", b"abc"),
    ("a{2,}b", b"ab"),
    (r"\bab\b", b"ab -"),
    (r"a\Bb", b"ab -"),
    (r"\b", b"a -"),
    (r"\B", b"a -"),
    (r"(?m:^a$)", b"a\nb"),
    (r"(?m:^)b|a(?m:$)", b"ab\n"),
    (r"(?Rm:^a$)", b"a\r\n"),
    (r"a$|ab", b"ab"),
    (r"(?i)ab", b"aAbB"),
    (r"^(?:a|ab)(?:c|bcd)$", b"abcd"),
    (r"a(?:$|b)", b"ab"),
    (r"(?:^|b)a", b"ab"),
    (r"(?s:.)*a(?s:.){3}", b"ab"),
    // Two byte tables live at once after `ab`: `a` and `c` fire the same
    // consumers there, with different targets in both.
    (r"(?:ab|cd|ef)(?:ac|ca|ee)", b"abcd"),
];

#[test]
fn results_match_the_oracle_and_the_grouped_stream() {
    for &(pattern, alphabet) in PATTERNS {
        let oracle = oracle(pattern);
        for (unroll, merge) in super::tests::CONFIGS {
            let re = compile_with(
                pattern,
                RegexConfig {
                    max_unroll_states: unroll,
                    merge_repetitions: merge,
                    ..Default::default()
                },
            );
            let label = format!("`{pattern}` unroll={unroll} merge={merge}");
            if let Err(e) = re.compiled_plan() {
                // Every pattern is admitted when its repetitions are
                // unrolled.
                assert_eq!(unroll, 0, "{label}: {e}");
                continue;
            }
            for (k, input) in all_strings(alphabet, 6).iter().enumerate() {
                check_input(&re, &oracle, input, k as u64, &label);
            }
        }
    }
}

/// Every byte as the previous and as the next one: all inputs of two
/// bytes, and those between two fixed bytes, for each assertion kind.
#[test]
fn every_byte_is_classified_as_the_others_see_it() {
    for pattern in [
        r"\b",
        r"\B",
        r"a\b|\Bb",
        r"(?m:^)a|b(?m:$)",
        r"(?Rm:^)a|b(?Rm:$)",
        r"(?m:$)(?s:.)(?m:^)",
        r"(?Rm:$)(?s:.)(?Rm:^)",
        r"\b{start}a|b\b{end}",
        r"^[a-f]|[^\x00-\x7f]$",
        r"(?i)k[^k]|[\x80-\xfe]\xff",
    ] {
        let re = compile(pattern);
        re.compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        let oracle = oracle(pattern);
        for x in 0..=255u8 {
            for y in 0..=255u8 {
                for input in [&[x, y][..], &[b'a', x, y, b'b']] {
                    check_compiled_only(&re, oracle.is_match(input), input, pattern);
                }
            }
        }
    }
}

/// Scan states on inputs long enough to scan: the bytes a state waits for
/// rare, frequent (so that scanning pauses) and absent, at chunk sizes on
/// both sides of the shortest scan.
#[test]
fn scan_states_agree_on_long_inputs() {
    let cases: &[(&str, &[&[u8]])] = &[
        ("foo", &[b"abcdefo", b"fo", b"fxo", b"abcde"]),
        ("foo$", &[b"abcdefo", b"fo", b"abcde"]),
        (r"(?m)^foo$", &[b"abcdefo\n", b"fo\n", b"\n"]),
        ("[ab]+z", &[b"abz", b"cdez", b"cdeab"]),
        ("x[^y]*y|k", &[b"abcdexyk", b"xa", b"ya", b"abc"]),
        (r"\bfoo\b|q", &[b"abcdefo q", b"fo ", b"abc"]),
        // A range of bytes leaves the start state, then a small class.
        (r"\d+\.\d+:\d+", &[b"abcdef 0.9:", b"01.:", b"abc"]),
        (r"[aeiou+-]k", &[b"xyzaeiou+-k", b"ak+", b"xyz"]),
        // Scans shared by states that differ in the previous byte's
        // class, and by a state with the one it falls back to.
        (r"\bfoo", &[b"abcde f.o", b"fo f", b" .f", b"abc"]),
        (
            r"\bfoo.{0,9}bar",
            &[b"abcde fo.bar", b"fo bar", b" .f", b"abc"],
        ),
        (r"foo\b.*\bbar", &[b"abcdefo bar.", b"fo.bar", b"abc"]),
        (r"(?m)^foo$|\bq\B", &[b"abcdefo\nq", b"fo\n", b"q .\n"]),
        (r"\d+\.\d+\.\d+", &[b"abcdef 0.9", b"01.", b"..a0"]),
        (r"\Bfoo\B|(?m)^\w+:", &[b"abcdefo \n:", b"fo:\n", b" .:"]),
        // Three and four states in one scan.
        (r"\ba$", &[b"bcdefa ", b"a ", b" .b"]),
        (r"\d+x$|\Bf", &[b"abcde0x f", b"0x", b"f 0", b"abc"]),
        // A state that could add its disagreements to the bytes looked
        // for without being reached.
        (r"[a-zA-Z][A-z]x", &[b"0123aZ_x", b"a_x", b"_^x", b"012"]),
        (r"[0-9a-f][0-f]x", &[b"zzzz0a:x", b"0:x", b":;x", b"zzz"]),
        (
            "((?:ASIA|AKIA|AROA|AIDA)([A-Z0-7]{16}))",
            &[b"ASIKROD0123abcxyz", b"AKIASD", b"abcxyz"],
        ),
        // One scan state of its own, for each search the loop of such a
        // plan builds in: two bytes, three, a class and a range (one byte
        // above), with register states beside it when counted (but for
        // the first range).
        (r"(?i)ab\d{2}", &[b"xyzaAbB01", b"aAb0", b"xyz"]),
        (r"[xyz]\d{2}", &[b"abcxyz09", b"x0", b"abc"]),
        (
            r"(?:ab|cd|ef|gh)\d{2}",
            &[b"zyxabcdefgh01", b"aceg0", b"zyx"],
        ),
        (r"[a-z]{3}\d", &[b"0123abz9", b"a0", b"012"]),
        (r"[a-z]\d{2}", &[b"0123abz9", b"a0", b"012"]),
    ];
    // Unrolled and with counters kept: the second has register states
    // beside the scans.
    let (mut scanned, mut shared, mut both) = (0, 0, 0);
    // The searches built into the loop of a plan with one scan state,
    // without register states and with.
    let (mut only, mut only_counted) = (BTreeSet::new(), BTreeSet::new());
    for (&(pattern, alphabets), counted) in cases.iter().flat_map(|c| [(c, false), (c, true)]) {
        let re = if counted {
            compile_with(pattern, counters())
        } else {
            compile(pattern)
        };
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        scanned += usize::from(plan.scan_states() > 0);
        shared += usize::from(plan.shared_scan_states() > 0);
        both += usize::from(plan.shared_scan_states() > 0 && plan.register_states() > 0);
        if plan.register_states() > 0 {
            only_counted.extend(plan.only_scan_search());
        } else {
            only.extend(plan.only_scan_search());
        }
        let oracle = oracle(pattern);
        let mut rng = Rng(0x5eed ^ pattern.len() as u64);
        for alphabet in alphabets {
            for round in 0..40 {
                // Mostly the first byte, so that the others are rare in
                // some rounds and frequent in others.
                let skew = 1 + round % 8 * 6;
                let len = 200 + rng.below(1800);
                let input: Vec<u8> = (0..len)
                    .map(|_| {
                        if rng.below(skew) == 0 {
                            alphabet[rng.below(alphabet.len())]
                        } else {
                            alphabet[0]
                        }
                    })
                    .collect();
                let expected = oracle.is_match(&input);
                for chunk in [input.len(), 1, 7, 15, 16, 17, 100, 333] {
                    let mut s = CompiledStream::new(&re).unwrap();
                    for part in input.chunks(chunk) {
                        s.chunk(&re, part);
                    }
                    assert_eq!(
                        s.finish(&re),
                        expected,
                        "`{pattern}` chunk {chunk} on {:?}",
                        String::from_utf8_lossy(&input)
                    );
                }
            }
        }
    }
    assert!(scanned >= 30, "{scanned} plans have a scan state");
    assert!(shared >= 18, "{shared} plans have a shared scan");
    assert!(both >= 1, "{both} plans have a shared scan and registers");
    let all = ["memchr", "memchr2", "memchr3", "memclass", "memrange"].into();
    assert_eq!(
        only, all,
        "searches built into the loop of a plan with one scan state"
    );
    assert_eq!(
        only_counted, all,
        "the same, with register states beside the scan state"
    );
}

/// The search built into the loop of a plan with one scan state finds
/// each of its bytes: one match, starting with that byte, planted after
/// filler without any, at the start of a chunk or at its end, near and
/// far, after a byte that leads nowhere or not.
#[test]
fn built_in_searches_find_each_of_their_bytes() {
    type Planted = fn(u8) -> Vec<u8>;
    // The pattern, whether unrolled, counted or both, and the match that
    // starts with a byte looked for.
    let cases: &[(&str, &[bool], Planted)] = &[
        (r"f\d{2}", &[false, true], |b| vec![b, b'0', b'1']),
        (r"(?i)ab\d{2}", &[false, true], |b| {
            vec![b, b'b', b'0', b'1']
        }),
        (r"[xyz]\d{2}", &[false, true], |b| vec![b, b'0', b'1']),
        (r"(?:ab|cd|ef|gh)\d{2}", &[false, true], |b| {
            vec![b, b + 1, b'0', b'1']
        }),
        (r"[a-z]{3}\d", &[false], |b| vec![b, b, b, b'0']),
        (r"[a-z]\d{2}", &[true], |b| vec![b, b'0', b'1']),
    ];
    let (mut only, mut only_counted) = (BTreeSet::new(), BTreeSet::new());
    for &(pattern, builds, planted) in cases {
        let oracle = oracle(pattern);
        for &counted in builds {
            let re = if counted {
                compile_with(pattern, counters())
            } else {
                compile(pattern)
            };
            let plan = re
                .compiled_plan()
                .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
            let search = plan
                .only_scan_search()
                .unwrap_or_else(|| panic!("`{pattern}` (counted: {counted}): one scan state"));
            assert_eq!(plan.register_states() > 0, counted, "`{pattern}`");
            if counted {
                &mut only_counted
            } else {
                &mut only
            }
            .insert(search);
            for b in plan.only_scan_bytes() {
                for before in [0, 1, 15, 16, 17, 63, 64, 255, 256, 300, 4100] {
                    // Without a byte looked for before the match, and with
                    // one that leads nowhere.
                    for lead in [&[][..], &[b, b'-']] {
                        let mut input = lead.to_vec();
                        input.resize(lead.len() + before, b'-');
                        let at = input.len();
                        input.extend(planted(b));
                        input.extend([b'-'; 20]);
                        let label = format!(
                            "`{pattern}` (counted: {counted}) {:?} after {before} bytes, \
                             lead {lead:?}",
                            b as char
                        );
                        let expected = oracle.is_match(&input);
                        assert!(expected, "{label}: no match planted");
                        // The match's first byte last in a chunk, then
                        // first.
                        for split in [at + 1, at] {
                            let (head, tail) = input.split_at(split);
                            run_chunks(&re, &oracle, &[head, tail], expected, &label);
                        }
                        for chunk in [input.len(), 16, 17, 100] {
                            let parts: Vec<&[u8]> = input.chunks(chunk).collect();
                            run_chunks(&re, &oracle, &parts, expected, &label);
                        }
                    }
                }
            }
        }
    }
    let all = ["memchr", "memchr2", "memchr3", "memclass", "memrange"].into();
    assert_eq!(only, all, "searches without register states");
    assert_eq!(only_counted, all, "searches with register states");
}

/// Pair scans run on this thread so far ([`PAIR_SCANS`]): a run made
/// some when this grows across it.
///
/// [`PAIR_SCANS`]: super::compiled::PAIR_SCANS
fn pair_scans() -> usize {
    super::compiled::PAIR_SCANS.with(std::cell::Cell::get)
}

/// Shared scans that stop at a byte that does not leave their states go
/// on for the pairs that may ([`Pairs`](super::compiled)): periodic
/// inputs where the bytes looked for come often but seldom after the
/// bytes that make them leave, with a match planted at the start, in the
/// middle, near the end and across chunk boundaries, and inputs where
/// the bytes looked for come in runs.
#[test]
fn pair_scans_agree() {
    // The pattern, the period of the filler, the bytes planted in it, and
    // whether the filler stops the scan where its states are not left
    // (where it does not, there is no pair scan to run).
    let cases: &[(&str, &[u8], &[u8], bool)] = &[
        (r"\d+\.\d+", b"1aaaa.a", b"12.3", true),
        (r"\d+\.\d+", b"1a..a.", b"0.0", true),
        (r"\d+\.\d+", b"1.a", b"9.9", false),
        (r"\d+\.\d+\.\d+", b"1aaaa.a1.aa", b"1.2.3", true),
        (r"\d+\.\d+:\d+", b"1aa.a1.:", b"1.2:3", true),
        // Registers beside a pair search for two ranges, counters kept.
        (r"\d+\.\d{2,40}", b"1aaaa.a", b"12.34", true),
        (r"\bfoo", b"af.ff", b" foo", true),
        (r"\Bfoo\B", b" fooaf", b"afoob", true),
        (r"\bfoobar\b", b"xfoobar foobarx", b" foobar ", true),
        (r"\bfoo.{0,9}bar", b"af fo.b", b" foo bar", true),
        (r"\bfoo.{0,9}bar", b"af foo xxxxxxxxxx", b" foo bar", true),
        (r"\ba$", b"bab ab", b" a", true),
    ];
    let (mut shared, mut counted_ranges) = (0, 0);
    for (&(pattern, period, planted, stops), counted) in
        cases.iter().flat_map(|c| [(c, false), (c, true)])
    {
        let re = if counted {
            compile_with(pattern, counters())
        } else {
            compile(pattern)
        };
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        shared += usize::from(plan.shared_scan_states() > 0);
        counted_ranges += usize::from(plan.register_states() > 0 && plan.pair_searches().0 > 0);
        let oracle = oracle(pattern);
        let filler: Vec<u8> = period.iter().copied().cycle().take(20_000).collect();
        for at in [None, Some(0), Some(700), Some(16 * 1024 - 2), Some(19_990)] {
            let mut input = filler.clone();
            if let Some(at) = at {
                input.splice(at..at, planted.iter().copied());
            }
            let expected = oracle.is_match(&input);
            for chunk in [input.len(), 1, 17, 1500, 16 * 1024] {
                let before = pair_scans();
                let mut s = CompiledStream::new(&re).unwrap();
                for part in input.chunks(chunk) {
                    s.chunk(&re, part);
                }
                let label = format!(
                    "`{pattern}` (counters kept: {counted}) chunk {chunk}, match planted at {at:?}"
                );
                assert_eq!(s.finish(&re), expected, "{label}");
                // Chunks long enough to scan, before the planted match.
                if chunk >= 1500 && at.is_none_or(|at| at > 0) {
                    assert_eq!(pair_scans() > before, stops, "{label}: pair scans");
                }
            }
        }
    }
    assert!(shared >= 22, "{shared} plans have a shared scan");
    assert!(
        counted_ranges >= 1,
        "{counted_ranges} plans have registers and a pair search for ranges"
    );
}

/// The state a pair scan leaves the stream in, where the match depends
/// on it.  At the end of a chunk without a pair, the state the last byte
/// leads to, not the one the scan started in; at a pair that begins with
/// a byte looked for, the state the byte before leads to.  None of the
/// inputs matches, but each would from the state the scan started in.
#[test]
fn pair_scans_rebuild_the_state() {
    let filler = |n: usize| b"aaaa.a".repeat(n);
    let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
        // The second chunk starts after a digit, and its scan for `.` in
        // the state after one; it ends after `a`, in the start state.
        (
            r"\d+\.\d+",
            vec![
                b"x1".to_vec(),
                [filler(50), b"aa".to_vec()].concat(),
                b".5".to_vec(),
            ],
        ),
        (
            r"\d+\.\d{2,40}",
            vec![
                b"x1".to_vec(),
                [filler(50), b"aa".to_vec()].concat(),
                b".55".to_vec(),
            ],
        ),
        // The pair `..` after `a`, found by a scan that started after a
        // digit.
        (
            r"\d+\.\.\d",
            vec![
                b"x1".to_vec(),
                [filler(50), b"a..5".to_vec(), filler(10)].concat(),
            ],
        ),
        // The pair `ff` after `a`, found by a scan that started where `\b`
        // holds before `f`.
        (
            r"\bff",
            vec![[b"af".repeat(100), b"aff".to_vec(), b"af".repeat(10)].concat()],
        ),
    ];
    for ((pattern, chunks), counted) in cases.iter().flat_map(|c| [(c, false), (c, true)]) {
        let re = if counted {
            compile_with(pattern, counters())
        } else {
            compile(pattern)
        };
        let input = chunks.concat();
        assert!(
            !oracle(pattern).is_match(&input),
            "`{pattern}` should not match"
        );
        let before = pair_scans();
        let mut s = CompiledStream::new(&re).unwrap();
        for part in chunks {
            s.chunk(&re, part);
        }
        let label = format!("`{pattern}` (counters kept: {counted})");
        assert!(!s.finish(&re), "{label} should not match");
        assert!(pair_scans() > before, "{label}: no pair scan ran");
    }
}

/// Which states share a scan: those that differ in the class of the
/// previous byte, and a state with the one it falls back to when that
/// one looks for more bytes; not a state whose fallback scans for no
/// more bytes than the two would.
#[test]
fn scans_are_shared_where_that_stops_less_often() {
    for (pattern, scans, shared) in [
        // The start state alone.
        ("foo", 1, 0),
        ("foo$", 1, 0),
        // The two start states, before a word byte and before another.
        (r"\bfoo", 2, 2),
        (r"\bfoo.{0,100}bar", 2, 2),
        // The start state for a digit; the state after a digit for the
        // dot, with the start state.
        (r"\d+\.x", 2, 1),
        // The start of a line could look for `f` with the state inside
        // a line, which looks for one byte too (the line feed): not
        // shared.
        (r"(?m)^foo", 1, 0),
        // Three states in a scan, and four (the most).
        (r"\ba$", 3, 3),
        (r"\W  ", 3, 3),
        (r"\d+x$|\Bf", 4, 4),
        // Two of a scan beside a scan of its own.
        (r"\dqq", 3, 2),
    ] {
        let re = compile_with(pattern, counters());
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        assert_eq!(
            (plan.scan_states(), plan.shared_scan_states()),
            (scans, shared),
            "`{pattern}`:\n{plan}"
        );
        // The dump says which.
        let shown = plan.to_string();
        assert_eq!(shown.matches(" scan for ").count(), scans, "{shown}");
        assert_eq!(
            shown.matches(" with other states, then pairs ").count(),
            shared,
            "{shown}"
        );
    }
    // The pairs of the state after a digit: a digit or a dot, then the
    // dot, as the range from the dot to `9` (`/` too) followed by it.
    let plan = compile(r"\d+\.\d+").compiled_plan().unwrap().to_string();
    assert!(
        plan.contains("scan for [2e] with other states, then pairs [2e-39][2e-2e]\n"),
        "{plan}"
    );
    // Those of the two start states of `\bfoo`, as a class table: a byte
    // not in a word, or `f`, then `f`.  With `\d+\.x` besides, the table
    // has more than it was built for.
    let re = compile(r"\bfoo");
    let plan = re.compiled_plan().unwrap();
    let shown = plan.to_string();
    assert_eq!(
        shown
            .matches(" then pairs by class table [00-2f 3a-40 5b-5e 60 66 7b-ff][66]\n")
            .count(),
        2,
        "{shown}"
    );
    assert_eq!(plan.pair_searches(), (0, 2));
    let shown = format!("{plan:?}");
    assert!(
        shown.contains("range_pair_searches: 0, class_pair_searches: 2"),
        "{shown}"
    );
    let shown = compile(r"\bfoo|\d+\.x")
        .compiled_plan()
        .unwrap()
        .to_string();
    assert!(
        shown.contains("[2e 30-39 66][2e] [00-2f 3a-40 5b-5e 60 66 7a-ff][66] (widened)\n"),
        "{shown}"
    );
}

/// `says_after` keeps one table per kind, indexed by the kind.
#[test]
fn every_assertion_kind_has_a_slot() {
    for &kind in AssertKind::ALL {
        assert!(
            (kind as usize) < super::compiled::ASSERT_KIND_SLOTS,
            "{kind:?}"
        );
    }
}

/// The construction replaces by `MATCH` a state whose closure matches with
/// the next byte unknown.  That is sound because such a pass holds
/// whatever follows: before every byte and at the end of the input.
#[test]
fn a_pass_before_an_unknown_byte_holds_whatever_follows() {
    for &kind in AssertKind::ALL {
        let prevs = std::iter::once(None).chain((0..=255u8).map(Some));
        for prev in prevs {
            for at_start in [prev.is_none(), false] {
                if at_start != prev.is_none() {
                    continue;
                }
                if kind.eval(at_start, false, prev, None) != AssertEval::Pass {
                    continue;
                }
                assert_eq!(
                    kind.eval(at_start, true, prev, None),
                    AssertEval::Pass,
                    "{kind:?} after {prev:?}, at the end"
                );
                for next in 0..=255u8 {
                    assert_eq!(
                        kind.eval(at_start, false, prev, Some(next)),
                        AssertEval::Pass,
                        "{kind:?} after {prev:?}, before {next:#04x}"
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// The coarsest stable partition by repeated refinement (Moore): each
/// round tells apart the states whose successors are already told apart.
fn moore(next: &[u32], stride: usize, finals: &[bool]) -> (Vec<u32>, usize) {
    let n = finals.len();
    let mut block: Vec<u32> = finals.iter().map(|&f| u32::from(f)).collect();
    let mut blocks = 0;
    loop {
        let mut seen: std::collections::HashMap<Vec<u32>, u32> = std::collections::HashMap::new();
        let mut refined = Vec::with_capacity(n);
        for s in 0..n {
            let mut sig = vec![block[s]];
            sig.extend(
                next[s * stride..(s + 1) * stride]
                    .iter()
                    .map(|&t| block[t as usize]),
            );
            let fresh = seen.len() as u32;
            refined.push(*seen.entry(sig).or_insert(fresh));
        }
        if seen.len() == blocks {
            return (refined, blocks);
        }
        blocks = seen.len();
        block = refined;
    }
}

/// Whether two partitions put the same states together.
fn same_partition(a: &[u32], b: &[u32]) -> bool {
    let mut a_to_b = std::collections::HashMap::new();
    let mut b_to_a = std::collections::HashMap::new();
    a.iter()
        .zip(b)
        .all(|(&x, &y)| *a_to_b.entry(x).or_insert(y) == y && *b_to_a.entry(y).or_insert(x) == x)
}

#[test]
fn minimise_agrees_with_refinement_on_random_automata() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for round in 0..4000 {
        let n = 1 + rng.below(40);
        let stride = 1 + rng.below(3);
        // Few targets and few finals, so that many states are equivalent.
        let targets = 1 + rng.below(n);
        let next: Vec<u32> = (0..n * stride).map(|_| rng.below(targets) as u32).collect();
        let finals: Vec<bool> = (0..n).map(|_| rng.below(4) == 0).collect();
        let (block, blocks) = minimise(&next, stride, &finals);
        let (expected, expected_blocks) = moore(&next, stride, &finals);
        assert_eq!(
            blocks, expected_blocks,
            "round {round}: {next:?} {finals:?}"
        );
        assert!(
            same_partition(&block, &expected),
            "round {round}: {next:?} {finals:?}: {block:?} is not {expected:?}"
        );
    }
}

/// [`moore`] from the kinds `initial`, a missing transition ([`NO_STEP`])
/// telling states apart like a target of its own.
fn moore_from(next: &[u32], stride: usize, initial: &[u32]) -> (Vec<u32>, usize) {
    let n = initial.len();
    let mut block = initial.to_vec();
    let mut blocks = 0;
    loop {
        let mut seen: std::collections::HashMap<Vec<u32>, u32> = std::collections::HashMap::new();
        let mut refined = Vec::with_capacity(n);
        for s in 0..n {
            let mut sig = vec![block[s]];
            sig.extend(next[s * stride..(s + 1) * stride].iter().map(|&t| {
                if t == NO_STEP {
                    u32::MAX
                } else {
                    block[t as usize]
                }
            }));
            let fresh = seen.len() as u32;
            refined.push(*seen.entry(sig).or_insert(fresh));
        }
        if seen.len() == blocks {
            return (refined, blocks);
        }
        blocks = seen.len();
        block = refined;
    }
}

#[test]
fn minimise_leaves_out_the_classes_a_kind_has_no_transition_on() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for round in 0..4000 {
        let n = 1 + rng.below(40);
        let stride = 1 + rng.below(5);
        let kinds = 1 + rng.below(4);
        // The classes each kind has a transition on: at least one.
        let has: Vec<Vec<bool>> = (0..kinds)
            .map(|_| {
                let mut has: Vec<bool> = (0..stride).map(|_| rng.below(2) == 0).collect();
                has[rng.below(stride)] = true;
                has
            })
            .collect();
        let initial: Vec<u32> = (0..n).map(|_| rng.below(kinds) as u32).collect();
        let targets = 1 + rng.below(n);
        let next: Vec<u32> = (0..n * stride)
            .map(|i| {
                if has[initial[i / stride] as usize][i % stride] {
                    rng.below(targets) as u32
                } else {
                    NO_STEP
                }
            })
            .collect();
        let (block, blocks) = minimise_from(&next, stride, &initial, kinds);
        let (expected, expected_blocks) = moore_from(&next, stride, &initial);
        assert_eq!(
            blocks, expected_blocks,
            "round {round}: {next:?} {initial:?}"
        );
        assert!(
            same_partition(&block, &expected),
            "round {round}: {next:?} {initial:?}: {block:?} is not {expected:?}"
        );
        // What padding to a real state gave: the same blocks.
        let to = rng.below(n) as u32;
        let padded: Vec<u32> = next
            .iter()
            .map(|&t| if t == NO_STEP { to } else { t })
            .collect();
        let (padded_block, padded_blocks) = minimise_from(&padded, stride, &initial, kinds);
        assert_eq!(blocks, padded_blocks, "round {round}: {next:?} {initial:?}");
        assert!(
            same_partition(&block, &padded_block),
            "round {round}: {next:?} {initial:?}: {block:?} is not {padded_block:?}"
        );
    }
}

#[test]
fn minimise_agrees_with_refinement_on_patterns() {
    for &(pattern, _) in PATTERNS {
        let re = compile(pattern);
        let raw = explore(
            &re.states,
            &re.classes,
            &re.byte_tables,
            re.grouped_plan().expect("admitted"),
            &CompiledLimits::DEFAULT,
        )
        .unwrap_or_else(|r| panic!("`{pattern}`: {r}"));
        let (block, blocks) = minimise(&raw.next, raw.stride, &raw.finals);
        let (expected, expected_blocks) = moore(&raw.next, raw.stride, &raw.finals);
        assert_eq!(blocks, expected_blocks, "`{pattern}`");
        assert!(same_partition(&block, &expected), "`{pattern}`");
        assert_eq!(
            re.compiled_plan().expect("admitted").states(),
            blocks,
            "`{pattern}`: the table has one row per block"
        );
    }
}

/// Subsumption leaves the table of every pattern as it is.
#[test]
fn subsumption_keeps_the_table() {
    let mut fewer = 0;
    for &(pattern, _) in PATTERNS {
        let re = compile(pattern);
        check_pruning(&re, pattern);
        let plain = build_with(&re, &unpruned()).expect("admitted");
        fewer +=
            usize::from(re.compiled_plan().expect("admitted").raw_states() < plain.raw_states());
    }
    assert!(fewer > 0, "no pattern of the list has a set to prune");
}

/// Patterns that tell a wrong relation from the right one: nodes that
/// cover each other (both must not go), a cover lost late (the nodes
/// before must be looked at again), and classes past the first.
#[test]
fn subsumption_corner_patterns() {
    for pattern in [
        "bb?[^a]*a",
        "(?:b{4})+b",
        ".a?b",
        "(?:(?:\\w.\\r*\\r|x[ac ]){1,}){2,5}[a-c]{4}x{1}",
        "[ab]x(?:b+a*(?:|x|[ab]?\\w+[bd]{2,4}\\w*){2,7}\\n{2,})b",
    ] {
        for unroll in [32, 4096] {
            let re = compile_with(
                pattern,
                RegexConfig {
                    max_unroll_states: unroll,
                    ..Default::default()
                },
            );
            if re.compiled_plan().is_err() {
                // Counted at this unrolling.
                assert_eq!(unroll, 32, "`{pattern}`");
                continue;
            }
            check_pruning(&re, pattern);
            let oracle = oracle(pattern);
            for input in all_strings(b"abx\n", 6) {
                check_compiled_only(&re, oracle.is_match(&input), &input, pattern);
            }
        }
    }
}

/// A random expression over a few bytes, with assertions.
fn random_pattern(rng: &mut Rng, depth: usize) -> String {
    const ATOMS: &[&str] = &[
        "a", "b", "c", " ", "\\n", "[ab]", "[^a]", "[a-c]", "\\w", "\\W", ".", "[ac ]",
    ];
    const ASSERTS: &[&str] = &["\\b", "\\B", "^", "$", "(?m:^)", "(?m:$)"];
    let mut out = String::new();
    for _ in 0..1 + rng.below(4) {
        let r = rng.below(100);
        if r < 12 {
            out.push_str(ASSERTS[rng.below(ASSERTS.len())]);
        } else if depth > 0 && r < 47 {
            out.push_str("(?:");
            for i in 0..1 + rng.below(3) {
                if i > 0 {
                    out.push('|');
                }
                if rng.below(12) != 0 {
                    out.push_str(&random_pattern(rng, depth - 1));
                }
            }
            out.push(')');
        } else {
            out.push_str(ATOMS[rng.below(ATOMS.len())]);
        }
        match rng.below(14) {
            0 => out.push('*'),
            1 => out.push('+'),
            2 => out.push('?'),
            3 => out.push_str(&format!("{{{}}}", 1 + rng.below(4))),
            4 => {
                let lo = rng.below(3);
                out.push_str(&format!("{{{},{}}}", lo, lo + 1 + rng.below(4)));
            }
            5 => out.push_str(&format!("{{{},}}", 1 + rng.below(3))),
            _ => {}
        }
    }
    out
}

/// Random patterns: the table with subsumption is the one without, and
/// answers as the oracle does.
#[test]
fn subsumption_keeps_the_table_of_random_patterns() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let strings = all_strings(b"abc \n", 4);
    let (mut admitted, mut fewer) = (0, 0);
    // Fewer where the build is slow.
    let count = if cfg!(debug_assertions) { 300 } else { 3000 };
    for n in 0..count {
        let pattern = random_pattern(&mut rng, 3);
        let Ok(oracle) = regex::bytes::RegexBuilder::new(&pattern)
            .unicode(false)
            .dot_matches_new_line(true)
            .build()
        else {
            continue;
        };
        for unroll in [32, 4096] {
            let Ok(re) = Regex::with_config(
                &pattern,
                RegexConfig {
                    grouped_nfa: GroupedNfaMode::Always,
                    compiled_control: true,
                    max_unroll_states: unroll,
                    ..Default::default()
                },
            ) else {
                continue;
            };
            let Ok(pruned) = re.compiled_plan() else {
                continue;
            };
            let label = format!("#{n} `{pattern}` unroll {unroll}");
            check_pruning(&re, &label);
            admitted += 1;
            if let Ok(plain) = build_with(&re, &unpruned()) {
                fewer += usize::from(pruned.raw_states() < plain.raw_states());
            }
            for input in &strings {
                check_compiled_only(&re, oracle.is_match(input), input, &label);
            }
        }
    }
    assert!(
        admitted > count / 2 && fewer > count / 20,
        "{admitted} admitted, {fewer} pruned"
    );
}

/// A relation that costs more than its budget is given up, and takes
/// nothing from the work the exploration may do.
#[test]
fn subsumption_over_budget_does_not_reject() {
    // Many branches whose successors are many: the pairs are costly.
    let mut pattern = String::from("(?:");
    for i in 0..40u8 {
        let (l, u) = ((b'a' + i % 26) as char, (b'A' + i % 26) as char);
        pattern.push_str(&format!("{l}(?:{u}A)?|"));
    }
    pattern.pop();
    pattern.push_str(")(?:");
    for i in 0..170u32 {
        pattern.push_str(&format!("[a-z{}A!]A{}|", i % 10, i % 10));
    }
    pattern.pop();
    pattern.push_str(")z");
    let re = compile(&pattern);
    let plain = build_with(&re, &unpruned()).expect("admitted");
    let tight = CompiledLimits {
        max_sim_work: 1 << 12,
        max_work: plain.work() + (1 << 16),
        ..CompiledLimits::DEFAULT
    };
    let skipped = build_with(&re, &tight).expect("admitted");
    assert_eq!(skipped.work(), plain.work());
    assert!(skipped.same_table(&plain));
    re.compiled_plan().expect("admitted at the default limits");
}

/// A relation that costs more than its budget is given up, not the build.
#[test]
fn subsumption_over_budget_is_skipped() {
    let re = compile("((?:ASIA|AKIA|AROA|AIDA)([A-Z0-7]{16}))");
    let plain = build_with(&re, &unpruned()).expect("admitted");
    let tight = CompiledLimits {
        max_sim_work: 64,
        ..CompiledLimits::DEFAULT
    };
    let skipped = build_with(&re, &tight).expect("admitted");
    assert_eq!(skipped.raw_states(), plain.raw_states());
    assert!(skipped.same_table(&plain));
}

/// The key pattern the plan starts from: thousands of raw states, a few
/// dozen after minimisation, and a stream of one id.
#[test]
fn a_long_unrolled_run_minimises_to_a_small_table() {
    let pattern = "((?:ASIA|AKIA|AROA|AIDA)([A-Z0-7]{16}))";
    let re = compile(pattern);
    let plan = re.compiled_plan().expect("admitted");
    let plain = build_with(&re, &unpruned()).expect("admitted");
    assert!(plain.raw_states() > 1000, "{plain:?}");
    // A position of the run covers the earlier ones and the prefixes.
    assert!(plan.raw_states() < 40, "{plan:?}");
    assert!(plan.same_table(&plain), "{plan}\n{plain}");
    // The 4 + 16 positions (the last is `MATCH`), a few states for the
    // overlapping prefixes, and `DEAD`.
    assert_eq!(plan.states(), 24, "{plan:?}");
    assert!(plan.work() < 1 << 20, "{plan:?}");
    assert_eq!(size_of::<CompiledStream>(), 32);
    assert_eq!(plan.stream_bytes(), 32);
    let oracle = oracle(pattern);
    for input in [
        &b"AKIAABCDEFGHIJKLMNOP"[..],
        b"xxAKIAKIAABCDEFGHIJKLMNOPQ",
        b"AKIAABCDEFGHIJKLMNO",
        b"ASIAASIAASIAASIAASI8",
        b"AIDAROAAAAAAAAAAAAAAAAAAA",
    ] {
        check_input(&re, &oracle, input, 7, pattern);
    }
}

#[test]
fn dead_and_match_stop_the_stream() {
    // Anchored: a first byte that is not `a` leaves no way to match.
    let re = compile("^ab");
    let mut s = CompiledStream::new(&re).unwrap();
    s.chunk(&re, b"x");
    assert_eq!(s.to_string(), "compiled control state=1 (dead)");
    s.chunk(&re, b"ab");
    assert!(!s.finish(&re));
    s.reset(&re);
    s.chunk(&re, b"ab");
    assert!(s.ismatch());
    assert_eq!(s.to_string(), "compiled control state=0 (match)");
    s.chunk(&re, b"zzz");
    assert!(s.finish(&re));
    assert_eq!(s.to_string(), "compiled control state=0 (match) finished");

    // A pattern that matches the empty input has matched before any byte.
    let re = compile("a*");
    assert!(CompiledStream::new(&re).unwrap().ismatch());
}

/// Patterns with counted scopes, and an alphabet that reaches their
/// branches.
const COUNTED: &[(&str, &[u8])] = &[
    ("a{3}b", b"ab"),
    ("a{0,2}b", b"ab"),
    ("^a{2,}$", b"ab"),
    ("x[xa]{3}y", b"xay"),
    ("x[xa]{3}$", b"xa"),
    ("(?:xa|xb)[xab]{4}", b"xab"),
    ("x(?:a|aa){2,3}y", b"xay"),
    ("#[0a]{3};", b"#0a;"),
    ("(a|aa){5}", b"ab"),
    ("a{1,3}a{3}", b"ab"),
    (".*(aa){6}", b"ab"),
    ("xa{2,5}yb{2,5}z", b"xaybz"),
    (r"\bx{2,3}\b", b"x a"),
    ("a.{0,3}c", b"abc"),
    ("a.{2,4}c.{1,2}d", b"acd"),
    ("[ab]{3}c", b"abc"),
    ("(?:ab){2,}c", b"abc"),
    ("(?:a{2}|b{3})c", b"abc"),
    ("a{2}$|b{3}", b"ab\n"),
    ("(?m:^a{2,3}$)", b"a\nb"),
    ("a{2}b{2}|a{3}c", b"abc"),
    ("x(?:ab|cd){2,3}y", b"xabcdy"),
    ("a[ab]{2,}b[ab]{3}", b"ab"),
    ("(?:a|b){2}c{0,2}a{2,}", b"abc"),
    // Two counts meet in one row of a scope that keeps the smallest.
    ("x(?:a|aa){0,4}y", b"xay"),
    ("x(?:a|ab|b){1,5}y", b"xaby"),
    // A row takes two rows that hold different counts.
    ("x(?:[ab]b|b){3}y", b"xaby"),
    // An increment takes two rows that hold different counts, and no row
    // takes two.
    ("x(?:ab?|x[ab]){2,3}y", b"xaby"),
    // A consumer with a byte table inside a counted body.
    ("^(ab|cd|ef){1,3}x$", b"abcdefx"),
    // States that differ only in what their final probe answers, and in
    // what their certain probe answers.
    (r"x[a ]{2}\b$|x[a ]{4}\B$", b"xa "),
    (r"x[a\n\t]{2}(?:(?m:^)|\b|\B)|x[a\n\t]{4}", b"xa\n\t"),
];

/// Every counter kept as a counter.
fn counters() -> RegexConfig {
    RegexConfig {
        max_unroll_states: 0,
        ..Default::default()
    }
}

/// All strings over `alphabet`, as long as about `budget` of them allow.
fn strings_within(alphabet: &[u8], budget: usize) -> Vec<Vec<u8>> {
    let mut len = 1;
    while alphabet.len().pow(len + 1) <= budget {
        len += 1;
    }
    all_strings(alphabet, len as usize)
}

#[test]
fn counted_patterns_match_the_oracle_and_the_grouped_stream() {
    let budget = if cfg!(debug_assertions) { 1500 } else { 20_000 };
    for &(pattern, alphabet) in COUNTED {
        let oracle = oracle(pattern);
        for config in [counters(), RegexConfig::default()] {
            let re = compile_with(pattern, config);
            let plan = re
                .compiled_plan()
                .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
            let rows = build_with(&re, &rows_only()).expect("admitted");
            for (k, input) in strings_within(alphabet, budget).iter().enumerate() {
                check_input(&re, &oracle, input, k as u64, pattern);
                check_against_rows(plan, &rows, input, oracle.is_match(input), pattern);
            }
        }
    }
}

/// The states before they are merged, without subsumption, are the
/// grouped stream's: after every byte the same raw nodes are live and the
/// registers are its rows, word for word.
#[test]
fn counted_states_are_the_grouped_rows() {
    let budget = if cfg!(debug_assertions) { 1500 } else { 20_000 };
    for (&(pattern, alphabet), integers) in COUNTED.iter().flat_map(|c| [(c, false), (c, true)]) {
        let limits = CompiledLimits {
            merge: false,
            max_sim_work: 0,
            integers,
            ..CompiledLimits::DEFAULT
        };
        let re = compile_with(pattern, counters());
        let grouped_plan = re.grouped_plan().expect("admitted");
        let plan = build_with(&re, &limits).unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        let Some(layout) = plan.layout() else {
            panic!("`{pattern}`: no register state")
        };
        let mut scratch = GroupedScratch::new();
        for input in strings_within(alphabet, budget) {
            let mut grouped = GroupedStream::new(&re, &mut scratch).expect("admitted");
            let mut stream = CompiledStream::on(&plan);
            for (at, &b) in input.iter().enumerate() {
                grouped.chunk(&re, &mut scratch, &[b]);
                stream.chunk_on(&plan, &[b]);
                let label = format!("`{pattern}` after {:?}", &input[..=at]);
                let (state, registers) = stream.parts();
                assert_eq!(stream.ismatch(), grouped.ismatch(), "{label}");
                if stream.ismatch() || state == 1 {
                    // Matched, or no match can follow: nothing is kept.
                    break;
                }
                for (n, (_, scope, row)) in grouped_plan.rows_iter().enumerate() {
                    let live = grouped.raw_active()[n / 64] >> (n % 64) & 1 != 0;
                    assert_eq!(
                        layout.has(state as usize, n as u32),
                        live,
                        "{label}: node {n}"
                    );
                    if live && scope != super::Scope::Outside {
                        let reg = layout.reg_of[n] as usize;
                        let counts = &grouped.raw()[row.range()];
                        // The count a register of one word keeps, plus
                        // one: the smallest or the largest of the row.
                        let least = counts
                            .iter()
                            .position(|&w| w != 0)
                            .map(|i| i as u64 * 64 + u64::from(counts[i].trailing_zeros()) + 1);
                        let most = counts
                            .iter()
                            .rposition(|&w| w != 0)
                            .map(|i| i as u64 * 64 + 64 - u64::from(counts[i].leading_zeros()));
                        match layout.kinds[n] {
                            0 => assert_eq!(
                                registers[reg..reg + counts.len()],
                                *counts,
                                "{label}: node {n}"
                            ),
                            1 => assert_eq!(Some(registers[reg]), least, "{label}: node {n}"),
                            _ => assert_eq!(Some(registers[reg]), most, "{label}: node {n}"),
                        }
                    }
                }
            }
            let expected = grouped.finish(&re, &mut scratch);
            assert_eq!(
                stream.finish_on(&plan),
                expected,
                "`{pattern}` on {input:?}"
            );
        }
    }
}

/// A plan without counters gives the same table through the construction
/// for plans with them.
#[test]
fn the_general_construction_agrees_without_counters() {
    let general = CompiledLimits {
        general: true,
        ..CompiledLimits::DEFAULT
    };
    for &(pattern, _) in PATTERNS {
        let re = compile(pattern);
        let plan = re.compiled_plan().expect("admitted");
        let other = build_with(&re, &general).unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        assert!(plan.same_table(&other), "`{pattern}`\n{plan}\n{other}");
    }
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let count = if cfg!(debug_assertions) { 200 } else { 2000 };
    for n in 0..count {
        let pattern = random_pattern(&mut rng, 3);
        let Ok(re) = Regex::with_config(
            &pattern,
            RegexConfig {
                grouped_nfa: GroupedNfaMode::Always,
                compiled_control: true,
                max_unroll_states: 4096,
                ..Default::default()
            },
        ) else {
            continue;
        };
        let Ok(plan) = re.compiled_plan() else {
            continue;
        };
        if plan.register_words() != 0 {
            continue;
        }
        match build_with(&re, &general) {
            Ok(other) => assert!(plan.same_table(&other), "#{n} `{pattern}`\n{plan}\n{other}"),
            Err(e) => panic!("#{n} `{pattern}`: {e}"),
        }
    }
}

/// Random patterns with their counters kept: answers as the oracle.
#[test]
fn random_counted_patterns_match_the_oracle() {
    let mut rng = Rng(0x6a09_e667_f3bc_c908);
    let strings = all_strings(b"abc \n", 5);
    let count = if cfg!(debug_assertions) { 150 } else { 3000 };
    let (mut admitted, mut registers, mut counts, mut mixed) = (0, 0, 0, 0);
    for n in 0..count {
        let pattern = random_pattern(&mut rng, 3);
        let Ok(oracle) = regex::bytes::RegexBuilder::new(&pattern)
            .unicode(false)
            .dot_matches_new_line(true)
            .build()
        else {
            continue;
        };
        let Ok(re) = Regex::with_config(
            &pattern,
            RegexConfig {
                grouped_nfa: GroupedNfaMode::Always,
                compiled_control: true,
                ..counters()
            },
        ) else {
            continue;
        };
        let Ok(plan) = re.compiled_plan() else {
            continue;
        };
        admitted += 1;
        registers += usize::from(plan.register_words() != 0);
        counts += usize::from(plan.count_registers() != 0);
        mixed += usize::from(
            plan.count_registers() != 0 && plan.register_words() > plan.count_registers(),
        );
        let rows = build_with(&re, &rows_only()).expect("admitted with counts");
        let label = format!("#{n} `{pattern}`");
        for (k, input) in strings.iter().enumerate() {
            if plan.count_registers() != 0 {
                check_against_rows(plan, &rows, input, oracle.is_match(input), &label);
            }
            if k % 7 == n % 7 {
                check_input(&re, &oracle, input, k as u64, &label);
            } else {
                check_compiled_only(&re, oracle.is_match(input), input, &label);
            }
        }
    }
    eprintln!(
        "{admitted} admitted, {registers} with registers, {counts} with counts, {mixed} mixed"
    );
    assert!(
        admitted > count / 2 && registers > count / 10 && counts > count / 20,
        "{admitted} admitted, {registers} with registers, {counts} with counts"
    );
}

#[test]
fn counted_limits_reject() {
    let re = compile_with("a{2,5}b{2,5}c{2,5}|a[ab]{3,9}b[bc]{3,9}", counters());
    let full = build_with(&re, &CompiledLimits::DEFAULT).expect("admitted");
    assert!(full.register_words() >= 2 && full.actions() > 0, "{full:?}");
    assert_eq!(full.stream_bytes(), 32 + 8 * full.register_words());
    let with = |f: fn(&mut CompiledLimits)| {
        let mut l = CompiledLimits::DEFAULT;
        f(&mut l);
        build_with(&re, &l).map(|p| p.states())
    };
    assert_eq!(
        with(|l| l.max_register_words = 1),
        Err(CompiledRejection::TooManyRegisters {
            words: full.register_words(),
            limit: 1
        })
    );
    assert_eq!(
        with(|l| l.max_outcomes = 2),
        Err(CompiledRejection::TooManyOutcomes { limit: 2 })
    );
    assert!(matches!(
        with(|l| l.max_table_bytes = 64),
        Err(CompiledRejection::TableTooLarge { limit: 64, .. })
    ));
    assert!(matches!(
        with(|l| l.max_raw_entries = 8),
        Err(CompiledRejection::RawTableTooLarge { limit: 8, .. })
    ));
    assert_eq!(
        with(|l| l.max_raw_states = 3),
        Err(CompiledRejection::TooManyRawStates { limit: 3 })
    );
    assert_eq!(
        with(|l| l.max_work = 50),
        Err(CompiledRejection::TooMuchWork { limit: 50 })
    );
    assert!(matches!(
        with(|l| l.max_states = 4),
        Err(CompiledRejection::TooManyStates { limit: 4, .. })
    ));
}

/// A merged plan reports a match as soon as the grouped stream does, when
/// fed byte by byte: the merge keeps apart the states whose certain probes
/// differ.
#[test]
fn merged_counted_states_report_a_certain_match() {
    let budget = if cfg!(debug_assertions) { 1500 } else { 20_000 };
    for &(pattern, alphabet) in COUNTED {
        let re = compile_with(pattern, counters());
        let plan = re.compiled_plan().expect("admitted");
        let mut scratch = GroupedScratch::new();
        for input in strings_within(alphabet, budget) {
            let mut grouped = GroupedStream::new(&re, &mut scratch).expect("admitted");
            let mut stream = CompiledStream::on(plan);
            for (at, &b) in input.iter().enumerate() {
                grouped.chunk(&re, &mut scratch, &[b]);
                stream.chunk_on(plan, &[b]);
                assert_eq!(
                    stream.ismatch(),
                    grouped.ismatch(),
                    "`{pattern}` after {:?}",
                    &input[..=at]
                );
            }
        }
    }
}

/// Registers of more than one word, up to the limit: on both sides of the
/// sizes of the step's temporaries (4, 16 and 128 words).
#[test]
fn wide_registers_match_the_oracle() {
    // (pattern, alternatives of the body, counts around which to test)
    type Case = (&'static str, &'static [&'static [u8]], &'static [usize]);
    let cases: &[Case] = &[
        ("y(?:ab|cd|ef){2,70}x", &[b"ab", b"cd", b"ef"], &[2, 64, 70]),
        ("y(?:abc|de){2,64}x", &[b"abc", b"de"], &[2, 64]),
        ("y(?:ab|cd){2,300}x", &[b"ab", b"cd"], &[2, 128, 300]),
        ("y(?:abcde|f){70,}x", &[b"abcde", b"f"], &[64, 70, 130]),
        ("y(?:ab){700,800}x", &[b"ab"], &[700, 800]),
        (
            "y(?:ab|cd){2,60}x|y(?:ab|ce){3,130}z",
            &[b"ab", b"cd", b"ce"],
            &[2, 60, 130],
        ),
    ];
    let mut rng = Rng(0x5eed_0fc4);
    let mut widest = 0;
    for &(pattern, alts, counts) in cases {
        let oracle = oracle(pattern);
        let re = compile_with(pattern, counters());
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        let rows = build_with(&re, &rows_only()).expect("admitted");
        assert!(rows.register_words() > 1, "`{pattern}`: {rows:?}");
        widest = widest.max(rows.register_words());
        let mut seed = 0;
        for &count in counts {
            for n in count.saturating_sub(2)..=count + 2 {
                for (head, tail) in [(&b"y"[..], &b"x"[..]), (b"yaby", b"z"), (b"yy", b"xabx")] {
                    let mut input = head.to_vec();
                    for _ in 0..n {
                        input.extend_from_slice(alts[rng.below(alts.len())]);
                    }
                    input.extend_from_slice(tail);
                    // A second run right behind the first.
                    input.extend_from_slice(b"y");
                    for _ in 0..rng.below(80) {
                        input.extend_from_slice(alts[rng.below(alts.len())]);
                    }
                    input.extend_from_slice(b"x");
                    seed += 1;
                    check_input(&re, &oracle, &input, seed, pattern);
                    check_against_rows(plan, &rows, &input, oracle.is_match(&input), pattern);
                }
            }
        }
    }
    assert!(
        widest > 16,
        "no register past the second temporary: {widest}"
    );
}

/// Which registers are one count: (pattern, registers, of one count,
/// words).
#[test]
fn registers_of_one_count_are_chosen_where_exact() {
    for (pattern, registers, counts, words) in [
        // Every incremented count breaks: the smallest.
        ("foo.{0,100}bar", 1, 1, 1),
        ("a.{1,1000}c", 1, 1, 1),
        // Counts saturate: the largest.
        ("x[xa]{3,}y", 1, 1, 1),
        ("x(?:a|aa){70,}y", 2, 2, 2),
        // A new `#` ends the count before: one count at a time.
        ("#[0a]{3};", 1, 1, 1),
        ("y(?:ab){700,800}x", 2, 2, 2),
        // Every break is the match: the largest.
        ("x[xa]{3}", 1, 1, 1),
        ("x(?:a|aa){2,3}", 2, 2, 2),
        // A byte or an assertion between the break and the match, and
        // rows of several counts: rows.
        ("x[xa]{3}y", 1, 0, 1),
        ("x[xa]{3}$", 1, 0, 1),
        ("(ab|c){5,300}x", 2, 0, 10),
        // One scope of each.
        ("x[xa]{3}y.{0,9}z", 2, 1, 2),
    ] {
        let re = compile_with(pattern, counters());
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        let rows = build_with(&re, &rows_only()).expect("admitted");
        assert_eq!(rows.count_registers(), 0, "`{pattern}`");
        assert_eq!(
            (plan.count_registers(), plan.register_words()),
            (counts, words),
            "`{pattern}`: {plan:?}"
        );
        assert_eq!(
            plan.register_words() - plan.count_registers() == 0,
            registers == counts,
            "`{pattern}`"
        );
        assert_eq!(plan.states(), rows.states(), "`{pattern}`");
    }
}

/// A run (the stream looks ahead for the bytes that do more than count
/// up, and adds the distance to the count) leaves the state and the
/// registers that stepping byte by byte leaves, however the input is cut:
/// for registers of one count and for rows.
#[test]
fn runs_agree_with_stepping() {
    // (pattern, bytes that are rare in the inputs, bytes that fill them)
    let cases: &[(&str, &[u8], &[u8])] = &[
        ("foo.{0,100}bar", b"fobar", b"xyz "),
        ("foo.{10,100}bar", b"fobar", b"xyz "),
        ("foo.{1,70}bar.{3,9}baz", b"fobarz", b"xy"),
        ("a.{0,1000}c", b"ac", b"b"),
        ("a.{30,}c", b"ac", b"b"),
        ("x[^y]{5,}y", b"xy", b"ab"),
        ("x[^y]{3,200}y", b"xy", b"ab"),
        ("#[0-9a-f]{6};", b"#;g", b"0a9f"),
        ("x[ab]{64}y", b"xy", b"ab"),
        ("x[ab]{60,130}y", b"xy", b"ab"),
        (r"\bx\w{2,90}\b", b"x .", b"ab"),
        // One count, kept below `min` and no further: the run stops there.
        ("#[^;#]{6,9};", b"#;", b"ab"),
        ("#[^;#]{6,};", b"#;", b"ab"),
        ("#[^;#]{40,70};x", b"#;x", b"ab"),
        // The byte at which a count breaks leads to another state: one
        // state is kept below `min` only, the other from `min` on only.
        ("#[^;#]{6,9}[^;#]x", b"#;x", b"ab"),
        ("#[^;#]{40,}[^;#]x", b"#;x", b"ab"),
        ("f.{10,100}[^f]z", b"fz", b"xy"),
        ("^a{2,300}b", b"b", b"a"),
        // The bytes that count up are few: the stream looks for the first
        // byte that is none of them.
        (r"x\s{2,40}y", b"xy", b" \t\n"),
        (r"x[ \t]{0,70}y", b"xy", b" \t"),
        ("x[a-f]{3,90}y", b"xy", b"abcdef"),
    ];
    let mut rng = Rng(0x0c5_c0de);
    let rounds = if cfg!(debug_assertions) { 40 } else { 400 };
    let (mut with_counts, mut with_rows) = (0, 0);
    for &(pattern, rare, fill) in cases {
        let oracle = oracle(pattern);
        let re = compile_with(pattern, counters());
        let counts = build_with(&re, &CompiledLimits::DEFAULT).expect("admitted");
        let rows = build_with(&re, &rows_only()).expect("admitted");
        // No run where the bytes to look for are too many
        // (`#[0-9a-f]{6};`).
        with_counts += usize::from(counts.count_registers() > 0 && counts.run_states() > 0);
        with_rows += usize::from(rows.run_states() > 0);
        // Two counts far apart in one row: the run ends when the larger
        // is gone, since the smaller does not break yet.
        let mut fixed: Vec<Vec<u8>> = Vec::new();
        if pattern == "f.{10,100}[^f]z" {
            for (a, b) in (84..=101).flat_map(|a| (0..=14).map(move |b| (a, b))) {
                let mut input = b"f".to_vec();
                input.resize(1 + a, b'x');
                input.push(b'f');
                input.resize(2 + a + b, b'x');
                input.push(b'z');
                fixed.push(input);
            }
        }
        for round in 0..rounds + fixed.len() {
            // Stretches of filling bytes, of lengths around the bounds.
            let mut input = fixed
                .get(round.wrapping_sub(rounds))
                .cloned()
                .unwrap_or_default();
            let random = input.is_empty();
            for _ in 0..if random { 1 + rng.below(6) } else { 0 } {
                for _ in 0..1 + rng.below(4) {
                    input.push(rare[rng.below(rare.len())]);
                }
                if rng.below(3) == 0 {
                    input.extend_from_slice(&pattern.as_bytes()[..3.min(pattern.len())]);
                }
                let stretch = [
                    0, 1, 2, 5, 9, 29, 30, 31, 63, 64, 65, 99, 100, 101, 129, 300,
                ][rng.below(16)]
                    + rng.below(3);
                for _ in 0..stretch {
                    input.push(fill[rng.below(fill.len())]);
                }
            }
            let expected = oracle.is_match(&input);
            for plan in [&counts, &rows] {
                let label = format!("`{pattern}` round {round} on {input:?}");
                let mut stepped = CompiledStream::on(plan);
                for &b in &input {
                    stepped.chunk_on(plan, &[b]);
                }
                let mut whole = CompiledStream::on(plan);
                whole.chunk_on(plan, &input);
                let mut cut = CompiledStream::on(plan);
                let mut rest = &input[..];
                while !rest.is_empty() {
                    let (head, tail) = rest.split_at(1 + rng.below(rest.len().min(150)));
                    cut.chunk_on(plan, head);
                    rest = tail;
                }
                for (name, stream) in [("whole", &mut whole), ("cut", &mut cut)] {
                    assert_eq!(stream.ismatch(), stepped.ismatch(), "{label}: {name}");
                    if !stepped.ismatch() && stepped.parts().0 != 1 {
                        assert_eq!(stream.parts(), stepped.parts(), "{label}: {name}");
                    }
                    assert_eq!(stream.finish_on(plan), expected, "{label}: {name}");
                }
                assert_eq!(stepped.finish_on(plan), expected, "{label}: stepped");
            }
        }
    }
    assert!(
        with_counts >= 5 && with_rows >= 5,
        "{with_counts} {with_rows}"
    );
}

/// Patterns a second reading found the tests blind to: an increment of
/// two rows; a state kept from `min` on that a count below `min` enters;
/// two counters in one step, the first with many counts kept as one;
/// a smallest count taken from two rows, in a plan of counts and in one
/// with rows too; bodies with a loop inside, whose actions are almost
/// runs (they give the count to another register, take two rows, or
/// come with a second increment); a state that every byte keeps.
#[test]
fn counts_and_runs_on_corner_patterns() {
    let cases: &[(&str, &[u8])] = &[
        ("(?:x|xc)(?:[ax]b?|c[ax]){2,4}y", b"xcaby"),
        ("^(?:x|xa)(?:ab|bab){2,3}y", b"xaby"),
        ("x(?:ab?|x[ab]){2,3}y", b"xaby"),
        ("(?:x(?:ab?|x[ab]){3}y)", b"xaby"),
        ("(?:#[^#]{6,}[^#]|[^#]q)x", b"#qxa"),
        ("(?:#[^#]{3,5}[^#]|[^#]q)x", b"#qxa"),
        ("xa{70,}y|xa{2,5}z", b"xayz"),
        ("x[xa]{3}z|x[xa]{70,}y", b"xayz"),
        ("x(?:ab?|x[ab]){1,3}y", b"xaby"),
        ("x(?:ab?|x[ab]){1,3}y|x[xa]{3}b", b"xaby"),
        ("x(?:a|aa){1,4}y|x[xa]{3}y", b"xay"),
        ("x(?:c[^cdy]*|[^cdy]d){2,5}y", b"xcady"),
        ("x(?:c[^cz]*[^cz]){2,5}[^cz]z", b"xcaz"),
        ("x(?:c[^cz]*|[^cz]){2,9}z", b"xcaz"),
        ("x(?:[^az]a*){3,6}z", b"xbaz"),
        ("x(?:[^az]a*){2,}z", b"xbaz"),
        ("x(?:[^z]c*|d[^dz]*){2,3}z", b"xcdaz"),
        ("x[^z]{3,9}y|x(?:c[^cz]*){2,5}[^z]z", b"xcazy"),
        ("x[^z]{2,}y|x(?:c[^cz]*){2,5}[^z]z", b"xcazy"),
        ("^x.{3,6}$", b"xa"),
    ];
    let budget = if cfg!(debug_assertions) { 1500 } else { 60_000 };
    for &(pattern, alphabet) in cases {
        let oracle = oracle(pattern);
        let re = compile_with(pattern, counters());
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        let rows = build_with(&re, &rows_only()).expect("admitted");
        for input in strings_within(alphabet, budget) {
            check_against_rows(plan, &rows, &input, oracle.is_match(&input), pattern);
        }
    }
}

/// A state that holds counts and from which no match can follow is the
/// dead state: the stream stops reading there.
#[test]
fn counted_states_without_a_match_ahead_are_dead() {
    // No boundary between `a` and `b`.
    let re = compile_with(r"^a{2,3}\bb", counters());
    let mut s = CompiledStream::new(&re).unwrap();
    s.chunk(&re, b"a");
    assert_eq!(s.parts().0, 1, "{s}");
    assert!(!s.finish(&re));
}

/// Cutting the byte classes by several sets at once gives the classes,
/// numbered alike, that cutting them by one set at a time does: from any
/// first partition, whatever the sets, their order and their repetitions.
#[test]
fn refining_by_sets_agrees_with_one_set_at_a_time() {
    let mut rng = Rng(0x3c6e_f372_fe94_f82b);
    for round in 0..500 {
        // A first partition, as the previous-byte classes give one.
        let (mut first, mut classes) = ([0u16; 256], 1);
        let (parts, seed) = (rng.below(4) as u64 + 1, rng.next());
        refine(&mut first, &mut classes, |b| {
            ((u64::from(b).wrapping_mul(seed) >> 32) % parts) as u32
        });
        let mut sets: Vec<[u64; 4]> = vec![[0; 4], [u64::MAX; 4]];
        for _ in 0..rng.below(12) {
            let mut set = [0u64; 4];
            match rng.below(4) {
                0 => set[rng.below(4)] |= 1 << rng.below(64),
                1 => {
                    let (lo, hi) = (rng.below(256), rng.below(256));
                    for b in lo.min(hi)..=lo.max(hi) {
                        set[b / 64] |= 1 << (b % 64);
                    }
                }
                2 => set = std::array::from_fn(|_| rng.next() & rng.next() & rng.next()),
                _ => set = std::array::from_fn(|_| rng.next()),
            }
            sets.push(set);
            if rng.below(4) == 0 {
                sets.push(set);
            }
        }
        let (mut one, mut one_classes) = (first, classes);
        for set in &sets {
            refine(&mut one, &mut one_classes, |b| {
                u32::from(set[usize::from(b) / 64] >> (b % 64) & 1 != 0)
            });
        }
        let (mut all, mut all_classes) = (first, classes);
        refine_by_sets(&mut all, &mut all_classes, &sets);
        assert_eq!(
            (all_classes, all),
            (one_classes, one),
            "round {round}: {sets:x?}"
        );
    }
}

/// The limits of a counted build at their exact values.
#[test]
fn counted_limits_are_exact() {
    let re = compile_with("a{2,5}b{2,5}c{2,5}|a[ab]{3,9}b[bc]{3,9}", counters());
    let full = build_with(&re, &CompiledLimits::DEFAULT).expect("admitted");
    let with = |f: &dyn Fn(&mut CompiledLimits)| {
        let mut l = CompiledLimits::DEFAULT;
        f(&mut l);
        build_with(&re, &l).map(|p| p.states())
    };
    let (bytes, work) = (full.table_bytes(), full.work());
    assert_eq!(with(&|l| l.max_table_bytes = bytes), Ok(full.states()));
    assert!(matches!(
        with(&|l| l.max_table_bytes = bytes - 1),
        Err(CompiledRejection::TableTooLarge { .. })
    ));
    assert_eq!(with(&|l| l.max_work = work), Ok(full.states()));
    assert_eq!(
        with(&|l| l.max_work = work - 1),
        Err(CompiledRejection::TooMuchWork { limit: work - 1 })
    );
    // A combination is charged beside its closure: 46,420 with the
    // charge, 15,244 without.
    assert!(work > 40_000, "{work}");
}

/// A step with many classes and many combinations stops at the work
/// limit within the step, not after it: the build is rejected soon after
/// the limit is passed.
#[test]
fn a_costly_row_stops_at_the_work_limit() {
    let alternatives: Vec<String> = (1..=250).map(|i| format!("[\\x00-\\x{i:02x}]Q")).collect();
    let pattern = format!(
        "{}|.{{2,100}}.A|.{{2,101}}.B|.{{2,102}}.C|.{{2,103}}.D",
        alternatives.join("|")
    );
    let re = compile_with(&pattern, counters());
    let ex_limit: u64 = 1 << 20;
    let limits = CompiledLimits {
        max_work: ex_limit,
        ..CompiledLimits::DEFAULT
    };
    let (result, work) = build_counting_work(&re, &limits);
    assert_eq!(
        result.err(),
        Some(CompiledRejection::TooMuchWork { limit: ex_limit })
    );
    assert!(
        work < ex_limit + ex_limit / 8,
        "{work} for a limit of {ex_limit}"
    );
}

#[test]
fn not_requested_without_the_option() {
    let re = Regex::new("abc").unwrap();
    assert_eq!(
        re.compiled_control_admission(),
        Err(CompiledControlError::NotRequested)
    );
    let mut memory = MatcherMemory::default();
    assert!(memory.matcher_compiled(&re).is_err());
    assert!(re.info().compiled_control.is_none());
    assert_eq!(re.info().memory.compiled_control, 0);
}

#[test]
fn the_option_does_not_change_selection_or_the_grouped_analysis() {
    for pattern in ["abc", "a{3}b", r"\bab\b", "(?:a|b)*c{2,5}"] {
        for grouped_nfa in [
            GroupedNfaMode::Disabled,
            GroupedNfaMode::Auto,
            GroupedNfaMode::Always,
        ] {
            let config = RegexConfig {
                grouped_nfa,
                ..Default::default()
            };
            let plain = Regex::with_config(pattern, config.clone()).unwrap();
            let with = Regex::with_config(
                pattern,
                RegexConfig {
                    compiled_control: true,
                    ..config
                },
            )
            .unwrap();
            let label = format!("`{pattern}` {grouped_nfa:?}");
            assert_eq!(with.engine(), plain.engine(), "{label}");
            assert_eq!(
                with.grouped_nfa_admission(),
                plain.grouped_nfa_admission(),
                "{label}"
            );
            // Built from a plan of its own when the grouped NFA is not
            // analysed.
            assert_ne!(
                with.compiled_control_admission(),
                Err(CompiledControlError::NotRequested),
                "{label}"
            );
            // The table is the same however the plan it is built from
            // came to be laid out.
            let always = compile_with(pattern, RegexConfig::default());
            assert_eq!(
                with.compiled_plan().map(|p| p.to_string()),
                always.compiled_plan().map(|p| p.to_string()),
                "{label}"
            );
            let info = with.info();
            assert!(info.compiled_control.is_some(), "{label}");
            // The grouped plan is accounted as without the option (when
            // there is none, the box that holds the experiment is).
            if plain.grouped_nfa_admission() != Err(super::GroupedNfaError::NotRequested) {
                assert_eq!(
                    info.memory.grouped_nfa,
                    plain.info().memory.grouped_nfa,
                    "{label}"
                );
            }
            assert!(info.memory.compiled_control > 0, "{label}");
        }
    }
}

#[test]
fn any_matcher_runs_the_variant() {
    let re = compile("ab+c");
    let mut memory = MatcherMemory::default();
    let mut m = memory.matcher_compiled(&re).unwrap();
    m.chunk(b"xab");
    assert!(!m.ismatch());
    assert!(format!("{m}").starts_with("compiled control state="));
    assert!(format!("{m:?}").starts_with("AnyMatcher::Compiled(CompiledMatcher("));
    m.chunk(b"bc");
    assert!(m.ismatch());
    assert!(m.finish());
}

#[test]
fn each_limit_rejects() {
    let re = compile("(?s:.)*a(?s:.){6}");
    let full = build_with(&re, &CompiledLimits::DEFAULT).expect("admitted");
    let (raw, states) = (full.raw_states(), full.states());
    // Only the oldest `a` matters: subsumption explores no other set.
    let plain = build_with(&re, &unpruned()).expect("admitted");
    assert!(plain.raw_states() > raw && raw > 2, "{full:?} {plain:?}");
    let limits = |f: fn(&mut CompiledLimits, usize), v: usize| {
        let mut l = CompiledLimits::DEFAULT;
        f(&mut l, v);
        build_with(&re, &l).map(|p| p.states())
    };
    assert_eq!(limits(|l, v| l.max_raw_states = v, raw), Ok(states));
    assert_eq!(
        limits(|l, v| l.max_raw_states = v, raw - 1),
        Err(CompiledRejection::TooManyRawStates { limit: raw - 1 })
    );
    assert!(matches!(
        limits(|l, v| l.max_raw_entries = v, 8),
        Err(CompiledRejection::RawTableTooLarge { limit: 8, .. })
    ));
    assert_eq!(limits(|l, v| l.max_states = v, states), Ok(states));
    assert_eq!(
        limits(|l, v| l.max_states = v, states - 1),
        Err(CompiledRejection::TooManyStates {
            states,
            limit: states - 1
        })
    );
    assert_eq!(
        limits(|l, v| l.max_work = v as u64, full.work() as usize),
        Ok(states)
    );
    assert_eq!(
        limits(|l, v| l.max_work = v as u64, 100),
        Err(CompiledRejection::TooMuchWork { limit: 100 })
    );
    let bytes = full.table_bytes();
    assert_eq!(limits(|l, v| l.max_table_bytes = v, bytes), Ok(states));
    assert_eq!(
        limits(|l, v| l.max_table_bytes = v, bytes - 1),
        Err(CompiledRejection::TableTooLarge {
            bytes,
            limit: bytes - 1
        })
    );
}

#[test]
fn a_grouped_rejection_is_reported() {
    // A nullable counted body: a zero-width cycle for the grouped analysis.
    let re = compile_with(
        "(?:a?){3}b",
        RegexConfig {
            max_unroll_states: 0,
            merge_repetitions: false,
            ..Default::default()
        },
    );
    let Err(super::GroupedNfaError::Rejected(r)) = re.grouped_nfa_admission() else {
        panic!("the grouped analysis rejects a nullable counted body");
    };
    assert_eq!(
        re.compiled_plan().err(),
        Some(CompiledControlError::Rejected(CompiledRejection::Grouped(
            r
        )))
    );
    let info = re.info().compiled_control.expect("requested");
    assert!(info.to_string().starts_with("rejected: "), "{info}");
}

/// Many branches that stay live on every byte, under states that depend
/// on the last two bytes: few enough raw states, but each step is long.
/// The work limit rejects it before the exploration takes seconds.
#[test]
fn long_steps_are_rejected_by_the_work_limit() {
    let mut branches: Vec<String> = (0..60u32)
        .map(|n| format!(r"[^\x{n:02x}]{{2}}\x{n:02x}"))
        .collect();
    for n in 0..300u32 {
        branches.push(format!(
            r"(?s:.)[^\xff]\x{:02x}\x{:02x}",
            0x40 + n / 16,
            0x40 + n % 16
        ));
    }
    let pattern = branches.join("|");
    let t = std::time::Instant::now();
    let re = compile(&pattern);
    assert_eq!(
        re.compiled_plan().err(),
        Some(CompiledControlError::Rejected(
            CompiledRejection::TooMuchWork {
                limit: CompiledLimits::DEFAULT.max_work
            }
        )),
        "after {:?}",
        t.elapsed()
    );
}

#[test]
#[should_panic(expected = "chunk on a finished stream")]
fn chunk_on_a_finished_stream_panics() {
    let re = compile("ab");
    let mut s = CompiledStream::new(&re).unwrap();
    s.finish(&re);
    s.chunk(&re, b"a");
}

#[test]
#[should_panic(expected = "finish on a finished stream")]
fn finish_on_a_finished_stream_panics() {
    let re = compile("ab");
    let mut s = CompiledStream::new(&re).unwrap();
    s.finish(&re);
    s.finish(&re);
}

#[test]
#[should_panic(expected = "used with a different regex")]
fn a_stream_with_another_regex_panics() {
    let (re, other) = (compile("ab"), compile("ab"));
    let mut s = CompiledStream::new(&re).unwrap();
    s.chunk(&other, b"a");
}

#[test]
fn the_plan_displays_its_table() {
    let re = compile("^ab");
    let plan = re.compiled_plan().unwrap();
    let text = plan.to_string();
    assert!(text.contains("states: 4 (from"), "{text}");
    assert!(text.contains("    0 match final: [0, 0, 0]"), "{text}");
    assert!(text.contains("    1 dead: [1, 1, 1]"), "{text}");
    assert!(format!("{plan:?}").contains("states: 4"), "{plan:?}");
    let dump = format!("{}", re.dump(false));
    assert!(
        dump.contains("Compiled control (experimental): admitted"),
        "{dump}"
    );
}

// ---------------------------------------------------------------------------
// Corpus report (milestone C1)
// ---------------------------------------------------------------------------

/// Admission, sizes and build time of the CRS corpus under each raw state
/// limit, in both compilations.  Run with
/// `cargo test --release -p rethoc-engine crs_report -- --ignored --nocapture`.
#[test]
#[ignore = "a report over the CRS corpus: run on request, in release"]
fn crs_report() {
    corpus_report("owasp-crs", &[1024, 4096, 16_384, 65_536]);
}

/// [`crs_report`] over the ET Open corpus, at the default limit and one
/// above it.
#[test]
#[ignore = "a report over the ET Open corpus: run on request, in release"]
fn et_report() {
    corpus_report("et-open", &[CompiledLimits::DEFAULT.max_raw_states, 65_536]);
}

/// [`crs_report`] over the Snort Community corpus.
#[test]
#[ignore = "a report over the Snort Community corpus: run on request, in release"]
fn snort_report() {
    corpus_report(
        "snort-community",
        &[CompiledLimits::DEFAULT.max_raw_states, 65_536],
    );
}

fn corpus_report(corpus: &str, caps: &[usize]) {
    use std::time::Instant;

    let patterns = crate::test_corpus::corpus_patterns(corpus);
    println!("{corpus}: {} unique patterns", patterns.len());
    for (name, unroll) in [
        ("default", crate::DEFAULT_MAX_UNROLL_STATES),
        ("counters", 0),
    ] {
        let regexes: Vec<Option<Regex>> = patterns
            .iter()
            .map(|p| {
                Regex::with_config(
                    p,
                    RegexConfig {
                        grouped_nfa: GroupedNfaMode::Always,
                        max_unroll_states: unroll,
                        ..Default::default()
                    },
                )
                .ok()
            })
            .collect();
        let failed = regexes.iter().filter(|r| r.is_none()).count();
        println!("\n== {name} compilation ({failed} do not compile) ==");
        for (cap, sim) in caps
            .iter()
            .copied()
            .flat_map(|cap| [(cap, CompiledLimits::DEFAULT.max_sim_work), (cap, 0)])
        {
            let limits = CompiledLimits {
                max_raw_states: cap,
                max_raw_entries: cap << 7,
                max_sim_work: sim,
                ..CompiledLimits::DEFAULT
            };
            let mut raw_states = 0usize;
            let mut reasons: std::collections::BTreeMap<&str, usize> = Default::default();
            let (mut admitted, mut states, mut bytes) = (0usize, Vec::new(), Vec::new());
            let mut work = 0u64;
            // Plans with registers; their words, those that are one
            // count, the words rows alone would take, and the states
            // with registers and with a run.
            let mut regs = [0usize; 6];
            // Scan states, those that share their scan, and the plans
            // that have some of each.
            let mut scans = [0usize; 4];
            let (mut time_ok, mut time_rejected, mut slowest) = (0.0f64, 0.0f64, (0.0f64, 0));
            for (i, re) in regexes.iter().enumerate() {
                let Some(re) = re else { continue };
                let t = Instant::now();
                let result = build_with(re, &limits);
                let dt = t.elapsed().as_secs_f64();
                if dt > slowest.0 {
                    slowest = (dt, i);
                }
                match result {
                    Ok(plan) => {
                        admitted += 1;
                        time_ok += dt;
                        states.push(plan.states());
                        bytes.push(plan.table_bytes());
                        work = work.max(plan.work());
                        raw_states += plan.raw_states();
                        scans[0] += plan.scan_states();
                        scans[1] += plan.shared_scan_states();
                        scans[2] += usize::from(plan.scan_states() > 0);
                        scans[3] += usize::from(plan.shared_scan_states() > 0);
                        if plan.register_words() > 0 {
                            let rows = build_with(
                                re,
                                &CompiledLimits {
                                    integers: false,
                                    ..limits
                                },
                            )
                            .map_or(0, |p| p.register_words());
                            for (sum, n) in regs.iter_mut().zip([
                                1,
                                plan.register_words(),
                                plan.count_registers(),
                                rows,
                                plan.register_states(),
                                plan.run_states(),
                            ]) {
                                *sum += n;
                            }
                        }
                    }
                    Err(r) => {
                        time_rejected += dt;
                        *reasons
                            .entry(match r {
                                CompiledRejection::Grouped(_) => "grouped analysis",
                                CompiledRejection::TooManyOutcomes { .. } => "outcomes",
                                CompiledRejection::TooManyRegisters { .. } => "registers",
                                CompiledRejection::DependentIncrement => "dependent increment",
                                CompiledRejection::TooManyRawStates { .. } => "raw states",
                                CompiledRejection::RawTableTooLarge { .. } => "raw entries",
                                CompiledRejection::TooMuchWork { .. } => "work",
                                CompiledRejection::TooManyStates { .. } => "states",
                                CompiledRejection::TableTooLarge { .. } => "table bytes",
                            })
                            .or_default() += 1;
                    }
                }
            }
            states.sort_unstable();
            bytes.sort_unstable();
            let pct = |v: &[usize], p: usize| {
                v.get((v.len() * p / 100).min(v.len().saturating_sub(1)))
                    .copied()
                    .unwrap_or(0)
            };
            println!(
                "raw cap {cap:>6}, pruning {}: admitted {admitted:>3}, {raw_states} raw states; \
                 rejected by {reasons:?}\n\
                 \x20   states p50 {} p90 {} max {}; u8 ids would fit {}\n\
                 \x20   scan states {} in {} plans, {} of them shared in {} plans\n\
                 \x20   table bytes p50 {} p90 {} max {} total {}\n\
                 \x20   build {:.3}s admitted, {:.3}s rejected, slowest {:.3}s (pattern {}); \
                 most work admitted {work}\n\
                 \x20   {} plans with registers: {} words, {} registers of one count \
                 ({} words as rows, where those fit); {} register states, {} with a run",
                if sim == 0 { "off" } else { "on" },
                pct(&states, 50),
                pct(&states, 90),
                states.last().copied().unwrap_or(0),
                states.iter().filter(|&&s| s <= 256).count(),
                scans[0],
                scans[2],
                scans[1],
                scans[3],
                pct(&bytes, 50),
                pct(&bytes, 90),
                bytes.last().copied().unwrap_or(0),
                bytes.iter().sum::<usize>(),
                time_ok,
                time_rejected,
                slowest.0,
                slowest.1,
                regs[0],
                regs[1],
                regs[2],
                regs[3],
                regs[4],
                regs[5],
            );
        }
    }
}

/// A counted gap unrolled into a counter-free plan: of the offsets at
/// which the gap was entered, the youngest covers the others, so the sets
/// grow with the gap and not with its subsets.
#[test]
fn subsumption_admits_unrolled_gaps() {
    for (pattern, states) in [
        ("foo.{0,100}bar", 506),
        ("\\bfoo\\b.{0,100}\\bbar\\b", 788),
        ("(ab|c){5,300}x", 13),
    ] {
        let re = compile_with(
            pattern,
            RegexConfig {
                max_unroll_states: 4096,
                ..Default::default()
            },
        );
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        assert_eq!(plan.states(), states, "`{pattern}`: {plan:?}");
        assert!(
            matches!(
                build_with(&re, &unpruned()),
                Err(CompiledRejection::TooManyRawStates { .. })
            ) || pattern.starts_with("(ab"),
            "`{pattern}`: admitted without subsumption"
        );
        let oracle = oracle(pattern);
        let mut input = Vec::new();
        for (k, piece) in [
            &b"foo"[..],
            b"fofoo",
            &[b'x'; 97],
            b"ba",
            b"foo bar",
            &[b'c'; 4],
            b"ababcab",
            &[b'x'; 101],
            b"bar",
            b"ccccccx",
        ]
        .into_iter()
        .enumerate()
        {
            input.extend_from_slice(piece);
            check_input(&re, &oracle, &input, k as u64, pattern);
        }
    }
}
