//! Prefilter selection and byte-scanning dispatch.
//!
//! When the DFA is in the DEAD state (no active threads), a prefilter
//! skips over large runs of irrelevant input at SIMD speed by scanning
//! for bytes that can possibly begin a match.
//!
//! The prefilter is computed at compile time from the NFA start state's
//! epsilon closure, collecting the set of bytes accepted by consuming
//! states reachable without passing through assertions.

use std::fmt;

use crate::memclass::MemclassTable;
use crate::{ByteMap, State, StateIdx};

/// A prefilter for skipping non-matching bytes in the input.
///
/// Derived from the NFA start state: the set of consuming states
/// reachable via epsilon transitions determines which input bytes can
/// possibly begin a match.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Prefilter {
    /// No prefilter — all bytes are potentially interesting (e.g. dot-star,
    /// empty pattern, or too many distinct start bytes).
    #[default]
    None,
    /// Exactly one byte can start a match.
    Memchr1(u8),
    /// Exactly two distinct bytes can start a match.
    Memchr2(u8, u8),
    /// Exactly three distinct bytes can start a match.
    Memchr3(u8, u8, u8),
    /// Four to [`MAX_PREFILTER_BYTES`] start bytes, exactly, searched via
    /// SIMD shuffle lookup tables: any set of up to eight bytes, and the
    /// larger sets that fit in a table (letters in both cases, hex
    /// digits).
    Memclass(MemclassTable),
    /// All start bytes fall in a contiguous range `[lo, hi]` (inclusive).
    /// Used when there are more than 8 distinct start bytes but they fit
    /// within a range of at most 16 values.
    Range(u8, u8),
}

impl fmt::Display for Prefilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Prefilter::None => write!(f, "none"),
            Prefilter::Memchr1(b) => write!(f, "memchr1({:?})", *b as char),
            Prefilter::Memchr2(a, b) => {
                write!(f, "memchr2({:?}, {:?})", *a as char, *b as char)
            }
            Prefilter::Memchr3(a, b, c) => {
                write!(
                    f,
                    "memchr3({:?}, {:?}, {:?})",
                    *a as char, *b as char, *c as char
                )
            }
            Prefilter::Memclass(t) => {
                let bytes: Vec<String> = (0..=255u8)
                    .filter(|&b| t.contains(b))
                    .map(|b| {
                        if b.is_ascii_graphic() {
                            format!("{:?}", b as char)
                        } else {
                            format!("0x{:02X}", b)
                        }
                    })
                    .collect();
                write!(f, "memclass({})", bytes.join(", "))
            }
            Prefilter::Range(lo, hi) => write!(f, "range(0x{:02X}..=0x{:02X})", lo, hi),
        }
    }
}

/// Dispatch on a [`Prefilter`]: evaluate `$none` for [`Prefilter::None`],
/// otherwise `$body` with `$find` bound to a closure
/// `|hay: &[u8]| -> Option<usize>` that returns the offset of the first
/// candidate byte.  The one place that maps a variant to its search; each
/// variant gets its own closure type, so a generic `$body` is compiled
/// once per variant with the search inlined, and a hot loop pays no
/// per-call dispatch.
///
/// The closures are `#[inline(always)]`: with one codegen unit and fat
/// LTO the inliner otherwise leaves the search out of line, and a range
/// search then costs about three times as many instructions per
/// candidate.  Each closure sits in a block because stable Rust accepts
/// an attribute on a block's tail expression but not directly on a
/// `let` initializer.
macro_rules! with_prefilter {
    ($prefilter:expr, $none:expr, |$find:ident| $body:expr) => {
        match $prefilter {
            $crate::Prefilter::None => $none,
            $crate::Prefilter::Memchr1(a) => {
                let $find = {
                    #[inline(always)]
                    |hay: &[u8]| memchr::memchr(a, hay)
                };
                $body
            }
            $crate::Prefilter::Memchr2(a, b) => {
                let $find = {
                    #[inline(always)]
                    |hay: &[u8]| memchr::memchr2(a, b, hay)
                };
                $body
            }
            $crate::Prefilter::Memchr3(a, b, c) => {
                let $find = {
                    #[inline(always)]
                    |hay: &[u8]| memchr::memchr3(a, b, c, hay)
                };
                $body
            }
            $crate::Prefilter::Memclass(t) => {
                let $find = {
                    #[inline(always)]
                    |hay: &[u8]| $crate::memclass::memclass(&t, hay)
                };
                $body
            }
            $crate::Prefilter::Range(lo, hi) => {
                let $find = {
                    #[inline(always)]
                    |hay: &[u8]| $crate::memrange::memrange(lo, hi, hay)
                };
                $body
            }
        }
    };
}
pub(crate) use with_prefilter;

impl Prefilter {
    /// Whether this byte can start a match.
    #[inline]
    pub(crate) fn accepts(&self, byte: u8) -> bool {
        match self {
            Self::None => true,
            Self::Memchr1(a) => byte == *a,
            Self::Memchr2(a, b) => byte == *a || byte == *b,
            Self::Memchr3(a, b, c) => byte == *a || byte == *b || byte == *c,
            Self::Memclass(table) => table.contains(byte),
            Self::Range(lo, hi) => (*lo..=*hi).contains(&byte),
        }
    }

    /// Identify an immediate candidate before starting a bulk search.
    /// Single literals use a word-wide comparison; the other filters check
    /// the first byte. A miss leaves the remaining search to the caller.
    #[inline]
    pub(crate) fn find_in_prefix(&self, hay: &[u8]) -> Option<usize> {
        if let Self::Memchr1(byte) = *self
            && let Some(word) = hay.first_chunk::<8>()
        {
            // The first zero byte is the first literal in input order.
            // A borrow can flag a later byte as well; only the first bit is used.
            let diff = u64::from_le_bytes(*word) ^ u64::from_le_bytes([byte; 8]);
            let zeros = diff.wrapping_sub(0x0101_0101_0101_0101) & !diff & 0x8080_8080_8080_8080;
            return (zeros != 0).then(|| zeros.trailing_zeros() as usize / 8);
        }
        hay.first().filter(|&&byte| self.accepts(byte)).map(|_| 0)
    }

    /// Offset of the first byte of `hay` that can start a match, or `None`
    /// if there is none.  Every byte is a candidate for [`Prefilter::None`].
    pub(crate) fn find(&self, hay: &[u8]) -> Option<usize> {
        match self {
            // The class table by reference.  Through the macro it is bound
            // by value, and whether that 32-byte copy is elided is up to
            // the optimiser; for a search called once per short stretch
            // the copy is a measurable part of the cost.  (The macro's
            // other users copy it once per chunk.)
            Prefilter::Memclass(t) => crate::memclass::memclass(t, hay),
            _ => with_prefilter!(*self, (!hay.is_empty()).then_some(0), |find| find(hay)),
        }
    }
}

/// Compute a prefilter from the NFA start state.
///
/// Returns `Prefilter::None` when no consuming states are reachable
/// (e.g. assertions block all paths) or when the byte set is too large
/// for any prefilter variant.  The caller is responsible for checking
/// whether the pattern can match empty (in which case every byte is
/// interesting and no prefilter helps).
pub(crate) fn compute_prefilter(
    start: StateIdx,
    states: &[State],
    classes: &[crate::ByteClassBits],
    byte_tables: &[ByteMap],
) -> Prefilter {
    start_bytes(start, states, classes, byte_tables).map_or(Prefilter::None, |set| select(&set))
}

/// The most byte values a class-table prefilter may accept.  Above it a
/// candidate is too common for skipping to pay: each one leaves the
/// scan loop for a search that stops at once or soon after.
///
/// A count, not a frequency: how common a byte is depends on the input,
/// which is unknown here.  On uniformly random input, a class of 32
/// values scans 1.8 times as fast as no prefilter on Tier 1 and 1.25
/// times on Tier 2; Tier 1 breaks even near 56 values (Tier 2 still
/// gains at 64).  32 leaves that margin for input where the class is
/// more common than its share of byte values.
const MAX_PREFILTER_BYTES: usize = 32;

/// Choose the search for a set of start bytes.
///
/// One to three bytes use memchr.  A set of more than 8 bytes within 16
/// consecutive values uses the range search, which accepts the whole
/// range: a superset, which is sound, at a lower cost per vector than a
/// class table.  Any other set of at most [`MAX_PREFILTER_BYTES`] uses a
/// class table when it fits in one.
pub(crate) fn select(start_bytes: &[bool; 256]) -> Prefilter {
    let bytes: Vec<u8> = (0..=255u8).filter(|&b| start_bytes[b as usize]).collect();
    match *bytes.as_slice() {
        [] => Prefilter::None,
        [a] => Prefilter::Memchr1(a),
        [a, b] => Prefilter::Memchr2(a, b),
        [a, b, c] => Prefilter::Memchr3(a, b, c),
        [lo, .., hi] if bytes.len() > 8 && hi - lo < 16 => Prefilter::Range(lo, hi),
        _ if bytes.len() <= MAX_PREFILTER_BYTES => {
            MemclassTable::from_set(start_bytes).map_or(Prefilter::None, Prefilter::Memclass)
        }
        _ => Prefilter::None,
    }
}

/// The bytes that can start a match, or `None` if they cannot be known
/// without running context.
///
/// Walks epsilon transitions from `start` to collect all bytes accepted
/// by reachable consuming states.  Follows `Split`, `CounterInstance` and
/// `CounterIncrement` (all epsilon states; the last is only reachable
/// when a counter body can match empty).  Bails on `Assert` (needs
/// runtime context — left for a future improvement).  Also `None` when
/// no consuming state is reachable.
pub(crate) fn start_bytes(
    start: StateIdx,
    states: &[State],
    classes: &[crate::ByteClassBits],
    byte_tables: &[ByteMap],
) -> Option<[bool; 256]> {
    let mut start_bytes = [false; 256];
    let mut stack = vec![start];
    let mut visited = vec![false; states.len()];
    let mut found_any = false;

    while let Some(idx) = stack.pop() {
        let i = idx.idx();
        if i >= states.len() || visited[i] {
            continue;
        }
        visited[i] = true;
        match states[idx] {
            State::Split { out, out1 } => {
                stack.push(out);
                stack.push(out1);
            }
            // CounterInstance is an epsilon state — follow through to
            // find consuming bytes in the counter body.
            State::CounterInstance { out, .. } => {
                stack.push(out);
            }
            State::Byte { byte, .. } => {
                start_bytes[byte as usize] = true;
                found_any = true;
            }
            State::ByteCI { byte, .. } => {
                start_bytes[byte as usize] = true;
                start_bytes[(byte ^ 0x20) as usize] = true;
                found_any = true;
            }
            State::Wildcard { .. } => {
                for b in 0..=255u8 {
                    start_bytes[b as usize] = true;
                }
                found_any = true;
            }
            State::ByteClassStatic { table, .. } => {
                for b in 0..=255u8 {
                    if table[b as usize] {
                        start_bytes[b as usize] = true;
                    }
                }
                found_any = true;
            }
            State::ByteClassCustom { class, .. } => {
                for b in 0..=255u8 {
                    if classes[class.idx()].contains(b) {
                        start_bytes[b as usize] = true;
                    }
                }
                found_any = true;
            }
            State::ByteTable { table, .. } => {
                for b in 0..=255u8 {
                    if byte_tables[table.idx()].0[b as usize] != StateIdx::NONE {
                        start_bytes[b as usize] = true;
                    }
                }
                found_any = true;
            }
            // Assert states need runtime context.  Bail entirely —
            // including bytes behind assertions would produce a
            // prefilter that finds candidates the DFA re-seeding
            // can't process (start_closure is empty when asserts
            // are present).
            State::Assert { .. } => {
                return None;
            }
            // A CounterIncrement is only reachable here, without consuming
            // a byte, when its body can match empty.  The match can then go
            // on past it: around the loop again, or out through the break
            // once enough (possibly empty) iterations are done.  Follow
            // both, so that the bytes after the repetition are candidates
            // too.  A superset of the true start bytes is always sound.
            State::CounterIncrement { out, out1, .. } => {
                stack.push(out);
                stack.push(out1);
            }
            State::Match => {}
        }
    }

    found_any.then_some(start_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Regex, RegexConfig};

    /// Helper: compile a pattern and return its prefilter.
    fn prefilter_for(pattern: &str) -> Prefilter {
        let re = Regex::new(pattern).unwrap();
        re.prefilter
    }

    /// Helper: compile with unrolling disabled (forces counters).
    fn prefilter_for_no_unroll(pattern: &str) -> Prefilter {
        let re = Regex::with_config(
            pattern,
            RegexConfig {
                max_unroll_states: 0,
                ..Default::default()
            },
        )
        .unwrap();
        re.prefilter
    }

    #[test]
    fn word_prefix_finds_the_first_literal_in_input_order() {
        for literal in 0..=255 {
            let filter = Prefilter::Memchr1(literal);
            for bits in 0_u16..256 {
                // XOR 1 in every other position exercises borrow propagation
                // beyond each true equality. Check every eight-byte hit mask.
                let word: [u8; 8] = std::array::from_fn(|i| {
                    if bits & (1 << i) != 0 {
                        literal
                    } else {
                        literal ^ 1
                    }
                });
                assert_eq!(
                    filter.find_in_prefix(&word),
                    word.iter().position(|&b| b == literal)
                );
            }
        }
    }

    #[test]
    fn singleton_membership_agrees_with_slice_search() {
        let filters = [
            Prefilter::None,
            Prefilter::Memchr1(255),
            Prefilter::Memchr2(0, 128),
            Prefilter::Memchr3(1, 127, 254),
            Prefilter::Memclass(MemclassTable::new(&[0, 15, 240, 255])),
            Prefilter::Range(176, 191),
        ];
        for filter in filters {
            for byte in 0..=255 {
                assert_eq!(filter.accepts(byte), filter.find(&[byte]).is_some());
            }
        }
    }

    // ── Basic variant selection ──

    #[test]
    fn test_single_literal() {
        assert!(matches!(prefilter_for("abc"), Prefilter::Memchr1(b'a')));
    }

    #[test]
    fn test_two_start_bytes() {
        // a|b merges to [a-b] class in HIR → 2 bytes.
        // But [ac] stays as class with 2 bytes.
        match prefilter_for("[ac]x") {
            Prefilter::Memchr2(a, b) => {
                assert_eq!(a, b'a');
                assert_eq!(b, b'c');
            }
            other => panic!("expected Memchr2, got {:?}", other),
        }
    }

    #[test]
    fn test_three_start_bytes() {
        match prefilter_for("[ace]x") {
            Prefilter::Memchr3(a, b, c) => {
                assert_eq!(a, b'a');
                assert_eq!(b, b'c');
                assert_eq!(c, b'e');
            }
            other => panic!("expected Memchr3, got {:?}", other),
        }
    }

    #[test]
    fn test_case_insensitive_two_start_bytes() {
        // (?i)a has 2 start bytes: a, A
        match prefilter_for("(?i)abc") {
            Prefilter::Memchr2(a, b) => {
                assert_eq!(a, b'A');
                assert_eq!(b, b'a');
            }
            other => panic!("expected Memchr2, got {:?}", other),
        }
    }

    #[test]
    fn test_memclass_six_bytes() {
        // (?i)[abc]x → 6 start bytes
        match prefilter_for("(?i)[abc]x") {
            Prefilter::Memclass(t) => {
                for &b in b"aAbBcC" {
                    assert!(t.contains(b), "should contain {}", b as char);
                }
                assert!(!t.contains(b'd'));
            }
            other => panic!("expected Memclass, got {:?}", other),
        }
    }

    #[test]
    fn test_memclass_eight_bytes() {
        match prefilter_for("(?i)[abcd]x") {
            Prefilter::Memclass(t) => {
                for &b in b"aAbBcCdD" {
                    assert!(t.contains(b));
                }
            }
            other => panic!("expected Memclass, got {:?}", other),
        }
    }

    /// The prefilter's accepted bytes, exactly.
    fn accepted(prefilter: Prefilter) -> Vec<u8> {
        (0..=255u8).filter(|&b| prefilter.accepts(b)).collect()
    }

    #[test]
    fn test_case_insensitive_alternation_gets_a_class() {
        // Ten start bytes spread over 0x44..=0x70: neither eight bytes
        // nor a short range, but two table bits, one per case pair row.
        let pf = prefilter_for("(?i)(get|post|put|delete|head|options|patch) ");
        assert!(matches!(pf, Prefilter::Memclass(_)), "got {pf:?}");
        let mut expected = b"dDgGhHoOpP".to_vec();
        expected.sort_unstable();
        assert_eq!(accepted(pf), expected);
    }

    #[test]
    fn test_sixteen_bytes_in_two_rows_get_a_class() {
        let pf = prefilter_for("(?i)[a-h]x");
        assert!(matches!(pf, Prefilter::Memclass(_)), "got {pf:?}");
        assert_eq!(accepted(pf).len(), 16);
    }

    #[test]
    fn test_short_dense_range_keeps_the_range_search() {
        // Sixteen consecutive values: the cheaper range search.
        assert!(matches!(
            prefilter_for("[a-p]x"),
            Prefilter::Range(b'a', b'p')
        ));
    }

    #[test]
    fn test_thirty_two_bytes_get_a_class() {
        let pf = prefilter_for("(?i)[a-p]x");
        assert!(matches!(pf, Prefilter::Memclass(_)), "got {pf:?}");
        assert_eq!(accepted(pf).len(), 32);
        let pf = prefilter_for(r"[\x20-\x3f]x");
        assert!(matches!(pf, Prefilter::Memclass(_)), "got {pf:?}");
        assert_eq!(accepted(pf).len(), 32);
    }

    #[test]
    fn test_more_than_thirty_two_bytes_no_prefilter() {
        // Thirty-three values, contiguous or not, even when a table fits.
        assert!(matches!(prefilter_for(r"[\x20-\x40]x"), Prefilter::None));
        assert!(matches!(prefilter_for("(?i)[a-p]x|qx"), Prefilter::None));
        assert!(matches!(prefilter_for(r"\wx"), Prefilter::None));
    }

    #[test]
    fn test_select_keeps_the_former_choices() {
        // Every set the former selection gave a prefilter keeps it.
        let set_of = |bytes: &[u8]| {
            let mut set = [false; 256];
            for &b in bytes {
                set[b as usize] = true;
            }
            set
        };
        let cases: &[&[u8]] = &[b"a", b"ab", b"abc", b"aAbBcCdD", b"\x00\x0f\xf0\xff"];
        for &bytes in cases {
            let set = set_of(bytes);
            assert_eq!(accepted(select(&set)), {
                let mut v = bytes.to_vec();
                v.sort_unstable();
                v
            });
        }
        // Nine bytes within sixteen values: the range, a superset.
        let set = set_of(&[0x40, 0x42, 0x44, 0x46, 0x48, 0x4A, 0x4C, 0x4E, 0x4F]);
        assert!(matches!(select(&set), Prefilter::Range(0x40, 0x4F)));
    }

    #[test]
    fn test_dot_star_no_prefilter() {
        // .* matches everything — no useful prefilter.
        assert!(matches!(prefilter_for(".*"), Prefilter::None));
    }

    // ── CounterInstance follow-through ──

    #[test]
    fn test_counter_does_not_defeat_prefilter() {
        // Pattern with a counter: (?:<...){100,} — the counter body
        // starts with '<', which should be found through the CI state.
        match prefilter_for("(?:<x){100,}") {
            Prefilter::Memchr1(b'<') => {}
            other => panic!("expected Memchr1('<'), got {:?}", other),
        }
    }

    #[test]
    fn test_alternation_with_counter_branch() {
        // <a...|(?:<...){100,} — both branches start with '<'.
        // The counter branch should not defeat the prefilter.
        match prefilter_for("<ax|(?:<bx){100,}") {
            Prefilter::Memchr1(b'<') => {}
            other => panic!("expected Memchr1('<'), got {:?}", other),
        }
    }

    #[test]
    fn test_counter_min_zero_still_gets_prefilter() {
        // {0,100} is lowered as (body{1,100})? — the ? creates a Split
        // where one branch has the CI, the other skips to continuation.
        // The CI branch contributes '<' to the prefilter.
        let pf = prefilter_for("(?:<x){0,100}y");
        assert!(
            !matches!(pf, Prefilter::None),
            "expected a prefilter, got None"
        );
    }

    // ── Assert bail-out ──

    #[test]
    fn test_assert_bails_prefilter() {
        // ^abc — the ^ assertion causes prefilter bail.
        assert!(matches!(prefilter_for("^abc"), Prefilter::None));
    }

    #[test]
    fn test_assert_in_alternation_bails() {
        // (?:^|/)abc — the ^ in one branch bails the entire prefilter.
        assert!(matches!(prefilter_for("(?:^|/)abc"), Prefilter::None));
    }

    #[test]
    fn test_word_boundary_bails() {
        assert!(matches!(prefilter_for(r"\bfoo"), Prefilter::None));
    }

    // ── Quantifiers ──

    #[test]
    fn test_plus_single_byte() {
        // a+ → self-loop Byte('a'), start closure has 'a'.
        match prefilter_for("a+x") {
            Prefilter::Memchr1(b'a') => {}
            other => panic!("expected Memchr1('a'), got {:?}", other),
        }
    }

    #[test]
    fn test_star_single_byte() {
        // a*x → Split(Byte('a'), next), start closure has 'a' and 'x'.
        match prefilter_for("a*x") {
            Prefilter::Memchr2(a, b) => {
                assert_eq!(a, b'a');
                assert_eq!(b, b'x');
            }
            other => panic!("expected Memchr2('a','x'), got {:?}", other),
        }
    }

    #[test]
    fn test_optional_single_byte() {
        // a?x → Split(Byte('a'), Byte('x')), start closure has 'a' and 'x'.
        match prefilter_for("a?x") {
            Prefilter::Memchr2(a, b) => {
                assert_eq!(a, b'a');
                assert_eq!(b, b'x');
            }
            other => panic!("expected Memchr2('a','x'), got {:?}", other),
        }
    }

    #[test]
    fn test_plus_case_insensitive() {
        // (?i)a+x → self-loop ByteCI('a'), start has 'A' and 'a'.
        match prefilter_for("(?i)a+x") {
            Prefilter::Memchr2(a, b) => {
                assert_eq!(a, b'A');
                assert_eq!(b, b'a');
            }
            other => panic!("expected Memchr2('A','a'), got {:?}", other),
        }
    }

    #[test]
    fn test_star_class() {
        // [ab]*x → start closure has 'a', 'b', 'x'.
        match prefilter_for("[ab]*x") {
            Prefilter::Memchr3(a, b, c) => {
                assert_eq!(a, b'a');
                assert_eq!(b, b'b');
                assert_eq!(c, b'x');
            }
            other => panic!("expected Memchr3, got {:?}", other),
        }
    }

    // ── Unrolling disabled (forces counters) ──

    #[test]
    fn test_no_unroll_single_counter() {
        // a{1,5}x with unrolling → tier 1, no counter.
        // Without unrolling → counter, CI in start path.
        // Both should get memchr1('a').
        match prefilter_for("a{1,5}x") {
            Prefilter::Memchr1(b'a') => {}
            other => panic!("expected Memchr1('a') with unroll, got {:?}", other),
        }
        match prefilter_for_no_unroll("a{1,5}x") {
            Prefilter::Memchr1(b'a') => {}
            other => panic!("expected Memchr1('a') without unroll, got {:?}", other),
        }
    }

    #[test]
    fn test_no_unroll_case_insensitive_counter() {
        // (?i)a{1,5}x → with unrolling: 2 start bytes (a, A).
        // Without unrolling: counter, CI leads to ByteCI('a').
        let pf = prefilter_for_no_unroll("(?i)a{1,5}x");
        match pf {
            Prefilter::Memchr2(a, b) => {
                assert_eq!(a, b'A');
                assert_eq!(b, b'a');
            }
            other => panic!("expected Memchr2('A','a'), got {:?}", other),
        }
    }

    #[test]
    fn test_no_unroll_alternation_with_counter() {
        // <a|(?:<b){3,10} — both start with '<'.
        // Without unrolling, the second branch uses a counter.
        match prefilter_for_no_unroll("<a|(?:<b){3,10}") {
            Prefilter::Memchr1(b'<') => {}
            other => panic!("expected Memchr1('<'), got {:?}", other),
        }
    }

    #[test]
    fn test_no_unroll_class_counter() {
        // [abc]{2,10}x — without unrolling, counter with ByteClass body.
        let pf = prefilter_for_no_unroll("[abc]{2,10}x");
        match pf {
            Prefilter::Memchr3(a, b, c) => {
                assert_eq!(a, b'a');
                assert_eq!(b, b'b');
                assert_eq!(c, b'c');
            }
            other => panic!("expected Memchr3('a','b','c'), got {:?}", other),
        }
    }

    // ── Counter bodies that can match empty (Bug 60) ──

    #[test]
    fn test_no_unroll_nullable_counter_body_includes_following_byte() {
        // Every iteration of (e?){3} can be empty, so a match can start
        // with the `d` after the repetition.
        for pattern in ["(e?){3}d", "(e*){1,3}d", "(e|){2,3}d", "(e*){2,}d"] {
            match prefilter_for_no_unroll(pattern) {
                Prefilter::Memchr2(b'd', b'e') => {}
                other => panic!("{pattern}: expected Memchr2('d','e'), got {:?}", other),
            }
        }
    }

    #[test]
    fn test_nullable_counter_body_default_settings() {
        // Too large to unroll with the default limit: the counter is kept.
        match prefilter_for("(e?){40}d") {
            Prefilter::Memchr2(b'd', b'e') => {}
            other => panic!("expected Memchr2('d','e'), got {:?}", other),
        }
    }

    #[test]
    fn test_no_unroll_nested_nullable_counter_bodies() {
        // Both loops can be skipped without consuming anything.
        match prefilter_for_no_unroll("((e?){2}f?){2}d") {
            Prefilter::Memchr3(b'd', b'e', b'f') => {}
            other => panic!("expected Memchr3('d','e','f'), got {:?}", other),
        }
    }

    #[test]
    fn test_no_unroll_nullable_inner_counter_stops_at_consuming_byte() {
        // The inner loop can be empty but the `x` after it cannot, so
        // nothing past `x` is a start byte.
        match prefilter_for_no_unroll("((e?){2}x){2}d") {
            Prefilter::Memchr2(b'e', b'x') => {}
            other => panic!("expected Memchr2('e','x'), got {:?}", other),
        }
    }

    // ── Display ──

    #[test]
    fn test_display_none() {
        assert_eq!(Prefilter::None.to_string(), "none");
    }

    #[test]
    fn test_display_memchr1() {
        assert_eq!(Prefilter::Memchr1(b'<').to_string(), "memchr1('<')");
    }

    #[test]
    fn test_display_memchr2() {
        assert_eq!(
            Prefilter::Memchr2(b'a', b'b').to_string(),
            "memchr2('a', 'b')"
        );
    }

    #[test]
    fn test_display_range() {
        assert_eq!(
            Prefilter::Range(0x41, 0x5A).to_string(),
            "range(0x41..=0x5A)"
        );
    }
}
