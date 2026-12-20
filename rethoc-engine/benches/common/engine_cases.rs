//! Fixtures that engines are timed against each other on, shared by
//! `compiled_control` (compiled control against Tier 1 and the grouped
//! NFA) and `regex_automata` (the rethoc engines against the
//! `regex-automata` engines): each case's pattern, its stream and the
//! unrolling the forced engines compile it with.  Each bench builds its
//! own engines and checks them against each other before timing.

#[expect(dead_code, reason = "only the fixtures' patterns and streams are used")]
#[path = "assertion_cases.rs"]
mod assertion;
#[expect(dead_code, reason = "only the fixtures' patterns and streams are used")]
#[path = "reengage_cases.rs"]
mod reengage;

/// Stream length of the assertion fixtures, as in `tier1_assertions`.
const ASSERTION_SIZE: usize = 256 * 1024;
/// Stream length of the text fixtures.
const TEXT_SIZE: usize = 1024 * 1024;

/// Lengths of the short streams: where a cold cache, or the cost of a
/// call, is the whole cost.
pub const SHORT: [usize; 2] = [64, 1500];

/// The key pattern the plan starts from: a long unrolled run.
pub const AWS_KEY: &str = "((?:ASIA|AKIA|AROA|AIDA)([A-Z0-7]{16}))";

/// A bounded gap, compiled with its count unrolled.
pub const GAP: &str = "foo.{0,100}bar";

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

/// One fixture.
pub struct Case {
    pub name: &'static str,
    pub pattern: &'static str,
    /// `max_unroll_states` of the configuration the forced engines use.
    pub unroll: usize,
    pub input: Vec<u8>,
}

/// The text the text fixtures run over.
fn text() -> Vec<u8> {
    (reengage::Case::named("control_tier1_literal_text").haystack)(TEXT_SIZE)
}

/// A unit of 150 bytes, `prefix` then `filler` repeated, over the text
/// length: a gap entered every 150 bytes.
fn entered(prefix: &[u8], filler: &[u8]) -> Vec<u8> {
    let mut unit = prefix.to_vec();
    unit.extend(filler.iter().copied().cycle().take(150 - prefix.len()));
    unit.iter().copied().cycle().take(TEXT_SIZE).collect()
}

/// The counter-free fixtures (and two gaps compiled with their counts
/// unrolled), in their order of timing.
pub fn counter_free() -> Vec<Case> {
    let mut all = Vec::new();
    let mut add = |name, pattern, unroll, input| {
        all.push(Case {
            name,
            pattern,
            unroll,
            input,
        })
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
        add(case.name, case.pattern, 32, (case.haystack)(TEXT_SIZE));
    }
    add("aws_key_text", AWS_KEY, 32, text());
    // Scans shared by several states, without registers: the two start
    // states of a word boundary, over text.  (The stream's loop comes in
    // four kinds, with register states or without and with shared scans
    // or without; `control_tier1_no_prefilter_text` is of this kind too.
    // A plan with one scan state, not shared, runs the loop of its kind
    // with the search built in, without register states or with: the
    // literal fixtures here, `tier2_gap_text` among the counted ones.)
    add("word_text", WORD, 32, text());
    // Two scan states, neither shared, without registers, over text: the
    // loop of the kind with neither, its two searches taking turns.
    add("query_text", QUERY, 32, text());
    // No scan state, without registers, over text: every byte a table
    // step.  (Tier 1 has a `memclass` prefilter for the first bytes.)
    add("keywords_text", KEYWORDS, 32, text());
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
    add("gap_text", GAP, 4096, text());
    add("gap_entered", GAP, 4096, entered(b"foo", b"x"));
    all
}

/// The counted fixtures: the re-engagement fixtures of the counting
/// tiers, then gaps entered every 150 bytes, in their order of timing.
pub fn counted() -> Vec<Case> {
    let mut all: Vec<Case> = reengage::CASES
        .iter()
        .filter(|c| c.tier >= 2)
        .map(|c| Case {
            name: c.name,
            pattern: c.pattern,
            unroll: 32,
            input: (c.haystack)(TEXT_SIZE / c.shrink),
        })
        .collect();
    let mut add = |name, pattern, input| {
        all.push(Case {
            name,
            pattern,
            unroll: 32,
            input,
        })
    };
    // A gap entered every 150 bytes and never left by `bar`: with plain
    // bytes in it, and with bytes that could start `bar` or `foo`.
    add("gap_entered", GAP, entered(b"foo", b"x"));
    add("gap_entered_near", GAP, entered(b"foo", b"xxxxxxbxxxxf"));
    // The same with a minimum, where a row keeps several counts.
    add("gap_min_entered", "foo.{10,100}bar", entered(b"foo", b"x"));
    add(
        "gap_min_entered_near",
        "foo.{10,100}bar",
        entered(b"foo", b"xxxxxxbxxxxf"),
    );
    // Register states and shared scans in one plan (the other counted
    // fixtures have registers only, but for
    // `tier2_word_boundary_gap_once`, which has one candidate): over
    // text, and with the gap entered every 150 bytes.
    add("word_gap_text", WORD_GAP, text());
    add("word_gap_entered", WORD_GAP, entered(b" foo", b"x"));
    add(
        "word_gap_entered_near",
        WORD_GAP,
        entered(b" foo", b"xxxxxxbxxxxf"),
    );
    all
}
