//! Tests of the compiled control variant: the construction against its
//! limits and an independent minimiser, and match results against the
//! `regex` crate and the exact grouped stream.

use super::compiled::{
    CompiledControlError, CompiledLimits, CompiledRejection, CompiledStream, build, explore,
    minimise,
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
        (
            "((?:ASIA|AKIA|AROA|AIDA)([A-Z0-7]{16}))",
            &[b"ASIKROD0123abcxyz", b"AKIASD", b"abcxyz"],
        ),
    ];
    let mut scanned = 0;
    for &(pattern, alphabets) in cases {
        let re = compile(pattern);
        let plan = re
            .compiled_plan()
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        scanned += usize::from(plan.scan_states() > 0);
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
    assert!(scanned >= 7, "{scanned} patterns have a scan state");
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
    assert_eq!(size_of::<CompiledStream>(), 16);
    assert_eq!(plan.stream_bytes(), 16);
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

#[test]
fn counted_scopes_are_rejected() {
    let re = compile_with(
        "a{3}b",
        RegexConfig {
            max_unroll_states: 0,
            ..Default::default()
        },
    );
    assert_eq!(
        re.compiled_plan().err(),
        Some(CompiledControlError::Rejected(CompiledRejection::Counters))
    );
    assert!(CompiledStream::new(&re).is_err());
    // Compilation, selection and the other engines are as without it.
    let mut memory = MatcherMemory::default();
    let mut m = memory.matcher(&re);
    m.chunk(b"xaaab");
    assert!(m.finish());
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
    use std::time::Instant;

    let patterns = super::compiled_control_tests::crs_patterns();
    println!("{} unique patterns", patterns.len());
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
        for (cap, sim) in [1024usize, 4096, 16_384, 65_536]
            .into_iter()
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
                    }
                    Err(r) => {
                        time_rejected += dt;
                        *reasons
                            .entry(match r {
                                CompiledRejection::Grouped(_) => "grouped analysis",
                                CompiledRejection::Counters => "counted scopes",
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
                 \x20   table bytes p50 {} p90 {} max {} total {}\n\
                 \x20   build {:.3}s admitted, {:.3}s rejected, slowest {:.3}s (pattern {}); \
                 most work admitted {work}",
                if sim == 0 { "off" } else { "on" },
                pct(&states, 50),
                pct(&states, 90),
                states.last().copied().unwrap_or(0),
                states.iter().filter(|&&s| s <= 256).count(),
                pct(&bytes, 50),
                pct(&bytes, 90),
                bytes.last().copied().unwrap_or(0),
                bytes.iter().sum::<usize>(),
                time_ok,
                time_rejected,
                slowest.0,
                slowest.1,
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
