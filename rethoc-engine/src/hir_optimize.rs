//! HIR normalization pass — simplifies redundant constructs before
//! NFA compilation.
//!
//! Applied in [`parse_hir`](crate::parse_hir) so that all code paths
//! (estimation, compilation, CLI) see the optimized tree.
//!
//! # Transformations
//!
//! 1. **Strip captures** — `(X)` → `X`.  This engine does not track
//!    capture groups, so the wrapper is pure overhead and hides
//!    structure from later passes.
//!
//! 2. **Collapse nested quantifiers** — redundant nesting of `?`, `*`,
//!    `+` is flattened to the minimal equivalent:
//!
//!    | Outer | Inner | Result |
//!    |-------|-------|--------|
//!    | `?`   | `?`   | `?`    |
//!    | `?`   | `+`   | `*`    |
//!    | `?`   | `*`   | `*`    |
//!    | `+`   | `?`   | `*`    |
//!    | `+`   | `+`   | `+`    |
//!    | `+`   | `*`   | `*`    |
//!    | `*`   | `?`   | `*`    |
//!    | `*`   | `+`   | `*`    |
//!    | `*`   | `*`   | `*`    |
//!
//! 3. **Deduplicate alternation branches** — removes duplicate
//!    sub-expressions and collapses multiple empty branches to one, in
//!    time linear in the size of the alternation.
//!
//! 4. **Drop zero-width no-ops** — a sub-expression that only matches
//!    the empty string (its assertions consume nothing) and that matches
//!    it at every position whatever the assertions say, such as `\b?`,
//!    `\b*`, `(?:\b^)*` or `(?:\b|)`, matches exactly what the empty
//!    regex does, and is removed.  `regex-syntax` already reduces
//!    `\b+`, `\b{2,}` to `\b` and `\b*` to `\b?`; this finishes the
//!    job.  A sub-expression that matches the empty string only where an
//!    assertion holds, such as `(?:\b|a)`, is not one: `(?:\b|a)*x`
//!    matches `bx`, `(?:\b|a){2,}x` does not.
//!
//! 5. **Deduplicate zero-width runs** — in a concatenation, consecutive
//!    zero-width sub-expressions all test the same position, so their
//!    order does not matter and a repeated one tests nothing new:
//!    `\b^\b` → `\b^`.  This is what makes a written `X(?:X)+` with a
//!    zero-width `X` the same as `X{2,}`, which `regex-syntax` reduces
//!    to `X`.  A new member is only compared with the last
//!    [`MAX_RUN_COMPARISONS`] (16) of its run, to keep the pass linear:
//!    past 16 distinct members, a repeat may be left in place (still
//!    correct, only not reduced).
//!
//! The pass is bottom-up: children are optimized before their parents,
//! so nested redundancies are caught in a single traversal.  The
//! `regex_syntax` smart constructors (`Hir::concat`, `Hir::alternation`,
//! `Hir::repetition`) provide additional normalization for free
//! (flattening, adjacent-literal merging, `{0,0}` → empty, etc.).

use std::hash::{Hash, Hasher};
use std::mem;

use indexmap::IndexSet;
use regex_syntax::hir::{Class, Hir, HirKind, Repetition};

/// Optimize an HIR tree by stripping captures, collapsing nested
/// quantifiers, deduplicating alternation branches, dropping zero-width
/// no-ops and deduplicating zero-width runs.
pub(crate) fn optimize(hir: Hir) -> Hir {
    drop_zero_width_no_op(optimize_node(hir))
}

/// One node of [`optimize`], its children optimized first.
fn optimize_node(hir: Hir) -> Hir {
    match hir.into_kind() {
        // Leaf nodes — pass through unchanged.
        HirKind::Empty => Hir::empty(),
        HirKind::Literal(lit) => Hir::literal(lit.0),
        HirKind::Class(cls) => Hir::class(cls),
        HirKind::Look(look) => Hir::look(look),

        // Strip captures — our engine ignores capture groups.
        HirKind::Capture(cap) => optimize(*cap.sub),

        // Concatenation — optimize children in place, let smart
        // constructor flatten/merge.
        HirKind::Concat(mut subs) => {
            optimize_children(&mut subs);
            dedup_zero_width_runs(Hir::concat(subs))
        }

        // Alternation — optimize children in place, deduplicate,
        // reconstruct.
        HirKind::Alternation(mut subs) => {
            optimize_children(&mut subs);
            dedup_branches(&mut subs);
            Hir::alternation(subs)
        }

        // Repetition — optimize sub, then try to collapse nested
        // quantifiers.
        HirKind::Repetition(rep) => {
            let sub = optimize(*rep.sub);
            collapse_repetition(rep.min, rep.max, rep.greedy, sub)
        }
    }
}

/// Optimize each child in `subs` in place, reusing the Vec allocation.
fn optimize_children(subs: &mut [Hir]) {
    for sub in subs.iter_mut() {
        let owned = mem::replace(sub, Hir::empty());
        *sub = optimize(owned);
    }
}

/// Build a `Hir::repetition` from parts, attempting to collapse
/// nested quantifiers first.
///
/// If `sub` is itself a repetition and both inner and outer are
/// unbounded quantifiers (`?`, `*`, `+`), collapse them:
///
/// - Both `min ≥ 1` → `+`  (at least one match required on both levels)
/// - Otherwise → `*`        (zero matches possible on at least one level)
fn collapse_repetition(outer_min: u32, outer_max: Option<u32>, greedy: bool, sub: Hir) -> Hir {
    // Only collapse unbounded quantifiers: ?(0,1), +(1,∞), *(0,∞).
    if !is_simple_quantifier(outer_min, outer_max) {
        return Hir::repetition(Repetition {
            min: outer_min,
            max: outer_max,
            greedy,
            sub: Box::new(sub),
        });
    }

    // Check if sub is also a simple quantifier.
    if let HirKind::Repetition(inner_rep) = sub.kind()
        && is_simple_quantifier(inner_rep.min, inner_rep.max)
    {
        // Both are simple quantifiers — collapse.
        //
        // Combined semantics:
        // - min: 1 only if BOTH require at least one (both +).
        // - max: unbounded unless BOTH are ? (max=1).
        let combined_min = if outer_min >= 1 && inner_rep.min >= 1 {
            1
        } else {
            0
        };
        let combined_max = match (outer_max, inner_rep.max) {
            (Some(1), Some(1)) => Some(1), // ?+? → ?
            _ => None,                     // any ∞ side → ∞
        };

        // Extract the innermost sub.
        let inner_sub = inner_rep.sub.clone();
        return Hir::repetition(Repetition {
            min: combined_min,
            max: combined_max,
            greedy,
            sub: inner_sub,
        });
    }

    // No collapse possible — just wrap.
    Hir::repetition(Repetition {
        min: outer_min,
        max: outer_max,
        greedy,
        sub: Box::new(sub),
    })
}

/// Returns `true` if `(min, max)` represents one of the three simple
/// unbounded quantifiers: `?` (0,1), `+` (1,∞), `*` (0,∞).
fn is_simple_quantifier(min: u32, max: Option<u32>) -> bool {
    matches!((min, max), (0, Some(1)) | (1, None) | (0, None))
}

/// Whether `hir` only ever matches the empty string: every match it has
/// is zero-width, so it is a test on one position.  The property
/// `regex-syntax` itself uses to cap repetitions of such expressions.
fn is_zero_width(hir: &Hir) -> bool {
    hir.properties().maximum_len() == Some(0)
}

/// Whether `hir` matches the empty string at every position of every
/// haystack.  An assertion never does, even inside a repetition: only an
/// empty expression, a repetition that may run zero times, and the
/// concatenations and alternations built from those.
fn matches_empty_everywhere(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Empty => true,
        HirKind::Literal(_) | HirKind::Class(_) | HirKind::Look(_) => false,
        HirKind::Capture(cap) => matches_empty_everywhere(&cap.sub),
        HirKind::Concat(subs) => subs.iter().all(matches_empty_everywhere),
        HirKind::Alternation(subs) => subs.iter().any(matches_empty_everywhere),
        HirKind::Repetition(rep) => rep.min == 0 || matches_empty_everywhere(&rep.sub),
    }
}

/// `hir`, or the empty expression when `hir` is a zero-width no-op: it
/// matches only the empty string, and matches it everywhere, so it
/// matches exactly what the empty expression does.
fn drop_zero_width_no_op(hir: Hir) -> Hir {
    if !matches!(hir.kind(), HirKind::Empty)
        && is_zero_width(&hir)
        && matches_empty_everywhere(&hir)
    {
        Hir::empty()
    } else {
        hir
    }
}

/// At most this many earlier members of a zero-width run are compared
/// with a new one, so that a long run of distinct assertions costs time
/// linear in its length.  Missing a duplicate only leaves it in place.
const MAX_RUN_COMPARISONS: usize = 16;

/// In a concatenation, drop every zero-width sub-expression equal to an
/// earlier one of the same run (consecutive zero-width sub-expressions).
///
/// Sound because each member of a run only matches the empty string, at
/// the one position the run is at: the run matches there when every
/// member does, whatever their order, and a member that is already in it
/// adds no condition.  The first occurrences keep their order.
fn dedup_zero_width_runs(hir: Hir) -> Hir {
    if !matches!(hir.kind(), HirKind::Concat(_)) {
        return hir;
    }
    let HirKind::Concat(subs) = hir.into_kind() else {
        unreachable!("checked above");
    };
    let mut kept: Vec<Hir> = Vec::with_capacity(subs.len());
    // Index in `kept` of the first member of the current run.
    let mut start = 0;
    for sub in subs {
        if !is_zero_width(&sub) {
            kept.push(sub);
            start = kept.len();
        } else if !run_has(&kept[start..], &sub) {
            kept.push(sub);
        }
    }
    Hir::concat(kept)
}

/// Whether `run` holds `sub`, looking at its last
/// [`MAX_RUN_COMPARISONS`] members only.
fn run_has(run: &[Hir], sub: &Hir) -> bool {
    run.iter().rev().take(MAX_RUN_COMPARISONS).any(|r| r == sub)
}

/// Remove duplicate branches from an alternation in place.
///
/// Uses `Hir`'s `PartialEq` to detect equal sub-trees.  Preserves
/// the first occurrence of each unique branch and the relative order.
/// The branches go through a hash set ([`BranchKey`]), so a wide
/// alternation costs time linear in its size (Bug 85): comparing each
/// branch with every earlier one took minutes on a pattern of 200,000
/// branches, before the compile limit rejected it.  The hasher is seeded
/// at random, so a pattern cannot be built to make every branch collide.
/// Nested alternations hash their branches again at each level: time
/// O(size × depth), the depth bounded by the parser's nesting limit.
fn dedup_branches(subs: &mut Vec<Hir>) {
    if subs.len() < 2 {
        return;
    }
    let unique: IndexSet<BranchKey, ahash::RandomState> = subs.drain(..).map(BranchKey).collect();
    subs.extend(unique.into_iter().map(|key| key.0));
}

/// A branch as a hash set key: `Hir`'s equality, and a [`structural_hash`]
/// that agrees with it (`regex-syntax` implements no `Hash` for its HIR).
struct BranchKey(Hir);

impl PartialEq for BranchKey {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(test)]
        tests::BRANCH_COMPARISONS.set(tests::BRANCH_COMPARISONS.get() + 1);
        self.0 == other.0
    }
}

impl Eq for BranchKey {}

impl Hash for BranchKey {
    fn hash<H: Hasher>(&self, hasher: &mut H) {
        structural_hash(&self.0, hasher);
    }
}

/// Feed `hir` to `hasher` so that equal expressions (`Hir`'s `PartialEq`,
/// which compares the kind and the properties derived from it) hash
/// equally.  `regex-syntax` does not implement `Hash` for its HIR.
/// Recursion is bounded by the parser's nesting limit, like the rest of
/// this pass.
fn structural_hash(hir: &Hir, hasher: &mut impl Hasher) {
    match hir.kind() {
        HirKind::Empty => hasher.write_u8(0),
        HirKind::Literal(lit) => {
            hasher.write_u8(1);
            lit.0.hash(hasher);
        }
        HirKind::Class(Class::Bytes(class)) => {
            hasher.write_u8(2);
            hasher.write_usize(class.ranges().len());
            for range in class.ranges() {
                hasher.write_u8(range.start());
                hasher.write_u8(range.end());
            }
        }
        HirKind::Class(Class::Unicode(class)) => {
            hasher.write_u8(3);
            hasher.write_usize(class.ranges().len());
            for range in class.ranges() {
                hasher.write_u32(u32::from(range.start()));
                hasher.write_u32(u32::from(range.end()));
            }
        }
        HirKind::Look(look) => {
            hasher.write_u8(4);
            hasher.write_u32(look.as_repr());
        }
        HirKind::Repetition(rep) => {
            hasher.write_u8(5);
            rep.min.hash(hasher);
            rep.max.hash(hasher);
            rep.greedy.hash(hasher);
            structural_hash(&rep.sub, hasher);
        }
        HirKind::Capture(cap) => {
            hasher.write_u8(6);
            cap.index.hash(hasher);
            cap.name.hash(hasher);
            structural_hash(&cap.sub, hasher);
        }
        HirKind::Concat(subs) | HirKind::Alternation(subs) => {
            hasher.write_u8(if matches!(hir.kind(), HirKind::Concat(_)) {
                7
            } else {
                8
            });
            hasher.write_usize(subs.len());
            for sub in subs {
                structural_hash(sub, hasher);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        /// Comparisons of two [`BranchKey`]s made on this thread.
        pub(super) static BRANCH_COMPARISONS: Cell<usize> = const { Cell::new(0) };
    }

    /// Helper: parse a pattern to HIR (without optimization), then
    /// optimize and return the result.
    fn opt(pattern: &str) -> Hir {
        use regex_syntax::ast::parse::ParserBuilder;
        use regex_syntax::hir::translate::TranslatorBuilder;
        let ast = ParserBuilder::new().build().parse(pattern).unwrap();
        let hir = TranslatorBuilder::new()
            .unicode(false)
            .utf8(false)
            .dot_matches_new_line(true)
            .build()
            .translate(pattern, &ast)
            .unwrap();
        optimize(hir)
    }

    /// Helper: parse a pattern to HIR without optimization (raw).
    fn raw(pattern: &str) -> Hir {
        use regex_syntax::ast::parse::ParserBuilder;
        use regex_syntax::hir::translate::TranslatorBuilder;
        let ast = ParserBuilder::new().build().parse(pattern).unwrap();
        TranslatorBuilder::new()
            .unicode(false)
            .utf8(false)
            .dot_matches_new_line(true)
            .build()
            .translate(pattern, &ast)
            .unwrap()
    }

    /// Assert that optimizing `input` produces the same HIR as the
    /// raw parse of `expected`.
    fn assert_opt(input: &str, expected: &str) {
        let optimized = opt(input);
        let expected_hir = raw(expected);
        assert_eq!(
            optimized, expected_hir,
            "\noptimize({input:?}) produced:\n  {optimized:?}\n\
             expected (from {expected:?}):\n  {expected_hir:?}"
        );
    }

    // ── Capture stripping ──

    #[test]
    fn test_strip_capture_simple() {
        assert_opt("(a)", "a");
    }

    #[test]
    fn test_strip_capture_nested() {
        assert_opt("((a))", "a");
    }

    #[test]
    fn test_strip_capture_in_concat() {
        assert_opt("(a)(b)", "ab");
    }

    #[test]
    fn test_strip_capture_preserves_quantifier() {
        assert_opt("(a){3}", "a{3}");
    }

    // ── Nested quantifier collapsing ──

    #[test]
    fn test_collapse_optional_optional() {
        // (a?)? → a?
        assert_opt("(a?)?", "a?");
    }

    #[test]
    fn test_collapse_plus_plus() {
        // (a+)+ → a+
        assert_opt("(a+)+", "a+");
    }

    #[test]
    fn test_collapse_star_star() {
        // (a*)* → a*
        assert_opt("(a*)*", "a*");
    }

    #[test]
    fn test_collapse_plus_star() {
        // (a+)* → a*
        assert_opt("(a+)*", "a*");
    }

    #[test]
    fn test_collapse_star_plus() {
        // (a*)+ → a*
        assert_opt("(a*)+", "a*");
    }

    #[test]
    fn test_collapse_optional_plus() {
        // (a?)+ → a*
        assert_opt("(a?)+", "a*");
    }

    #[test]
    fn test_collapse_optional_star() {
        // (a?)* → a*
        assert_opt("(a?)*", "a*");
    }

    #[test]
    fn test_collapse_plus_optional() {
        // (a+)? → a*
        assert_opt("(a+)?", "a*");
    }

    #[test]
    fn test_collapse_star_optional() {
        // (a*)? → a*
        assert_opt("(a*)?", "a*");
    }

    // ── Triple nesting ──

    #[test]
    fn test_collapse_triple_optional() {
        // ((a?)?)? → a?  (two rounds of collapsing)
        assert_opt("((a?)?)?", "a?");
    }

    #[test]
    fn test_collapse_triple_plus() {
        assert_opt("((a+)+)+", "a+");
    }

    #[test]
    fn test_collapse_triple_star() {
        assert_opt("((a*)*)*", "a*");
    }

    // ── Non-simple quantifiers are NOT collapsed ──

    #[test]
    fn test_no_collapse_bounded() {
        // (a{2,4})+ — inner is bounded, not a simple quantifier
        // Should NOT collapse.
        let optimized = opt("(a{2,4})+");
        // The outer + wraps a{2,4}.  Verify it's still a Repetition
        // wrapping a Repetition.
        match optimized.kind() {
            HirKind::Repetition(outer) => {
                assert_eq!(outer.min, 1);
                assert_eq!(outer.max, None);
                match outer.sub.kind() {
                    HirKind::Repetition(inner) => {
                        assert_eq!(inner.min, 2);
                        assert_eq!(inner.max, Some(4));
                    }
                    other => panic!("expected inner Repetition, got {other:?}"),
                }
            }
            other => panic!("expected outer Repetition, got {other:?}"),
        }
    }

    // ── Alternation dedup ──

    #[test]
    fn test_dedup_alternation_equal_branches() {
        // ab|ab|cd → ab|cd
        assert_opt("ab|ab|cd", "ab|cd");
    }

    #[test]
    fn test_dedup_alternation_empty_branches() {
        // (||||a) has 5 empty branches + a.  Dedup to (?:|a).
        // Use non-capturing group in expected since captures are stripped.
        assert_opt("(||||a)", "(?:|a)");
    }

    #[test]
    fn test_dedup_alternation_all_same() {
        // a|a|a → a
        assert_opt("a|a|a", "a");
    }

    #[test]
    fn test_dedup_alternation_far_apart() {
        assert_opt("ab|cd|ab|ef|cd|gh|ab", "ab|cd|ef|gh");
    }

    /// Equal expressions hash equally, written in different ways that
    /// parse or optimize to the same tree.
    #[test]
    fn test_structural_hash_agrees_with_eq() {
        use std::hash::BuildHasher;
        let patterns = [
            "ab",
            "(?:ab)",
            "(ab)",
            "a{1}b",
            "a",
            "[a]",
            "[ab]",
            "a|b",
            "[a-b]",
            "a?",
            "a{0,1}",
            "a*",
            "(?:a+)*",
            "a+",
            "a+?",
            "a{2,}",
            "aa+",
            "a{2,5}",
            r"\b",
            r"\B",
            "^",
            "$",
            "(?m:^)",
            r"(?:\b|a)",
            r"(?:a|\b)",
            "(?:ab|cd)",
            "(?:ab|cd)e",
            "",
            "(?:)",
            "(?i)a",
            "[aA]",
            "(?u:é)",
            "(?u:[é-ê])",
            "(?u:[é-ë])",
            "[a&&b]",
            r"\xff",
        ];
        let hashes = ahash::RandomState::new();
        let hash = |hir: &Hir| {
            let mut hasher = hashes.build_hasher();
            structural_hash(hir, &mut hasher);
            hasher.finish()
        };
        let hirs: Vec<Hir> = patterns
            .iter()
            .flat_map(|pattern| [raw(pattern), opt(pattern)])
            .collect();
        let mut equal_pairs = 0;
        for x in &hirs {
            for y in &hirs {
                if x == y {
                    assert_eq!(hash(x), hash(y), "{x:?} and {y:?}");
                    equal_pairs += 1;
                }
            }
        }
        assert!(
            equal_pairs > 2 * hirs.len(),
            "only {equal_pairs} equal pairs"
        );
    }

    /// Bug 85: an alternation of 200,000 branches, half of them repeats.
    /// Each repeat is compared with its first occurrence, and distinct
    /// branches rarely (the hash set compares entries whose short tags
    /// collide, a few per cent): comparing each branch with every earlier
    /// one made 10^10 comparisons.
    #[test]
    fn test_dedup_wide_alternation() {
        const DISTINCT: usize = 100_000;
        let branch = |i: usize| Hir::literal(format!("x{i:06}y").into_bytes());
        let mut subs: Vec<Hir> = (0..DISTINCT).chain(0..DISTINCT).map(branch).collect();
        BRANCH_COMPARISONS.set(0);
        dedup_branches(&mut subs);
        let comparisons = BRANCH_COMPARISONS.get();
        assert_eq!(subs.len(), DISTINCT);
        assert!(subs.iter().enumerate().all(|(i, sub)| *sub == branch(i)));
        assert!(
            (DISTINCT..2 * DISTINCT).contains(&comparisons),
            "{comparisons} comparisons"
        );
    }

    // ── Combined: capture strip + quantifier collapse ──

    #[test]
    fn test_capture_then_collapse() {
        // ((a+))+ → a+  (strip capture exposes inner +, then collapse)
        assert_opt("((a+))+", "a+");
    }

    #[test]
    fn test_deep_capture_and_collapse() {
        // (((a?))?)? → a?
        assert_opt("(((a?)?)?)", "a?");
    }

    // ── Zero-width no-ops ──

    #[test]
    fn test_drop_zero_width_no_ops() {
        for (input, expected) in [
            (r"\b?x", "x"),
            (r"\b*x", "x"),
            (r"x\b?", "x"),
            (r"(?:\b^)*x", "x"),
            (r"(?:\b|^)?x", "x"),
            (r"(?:\b|)x", "x"),
            (r"(?:|\b)x", "x"),
            (r"(?:\b|)+x", "x"),
            (r"(?:\b?)+x", "x"),
            (r"(?:\b?){3,}x", "x"),
            (r"(?:\b{2,})?x", "x"),
            (r"(?:\b){0,3}x", "x"),
            (r"(?:(?:\b|$)?^?)x", "x"),
            // The removal joins the literals around it.
            (r"a(?:\b|)b", "ab"),
            // A whole pattern that is a no-op is the empty regex.
            (r"\b?", ""),
            (r"(?:\b|$)*", ""),
            // A no-op branch becomes the empty branch.
            (r"(?:a|\b?)x", "(?:a|)x"),
        ] {
            assert_opt(input, expected);
        }
    }

    /// A concatenation is a no-op only if all its members are.  Children
    /// are optimized first, so the only concatenation the check sees with
    /// a no-op member is one `regex-syntax` builds itself: the common
    /// prefix it lifts out of an alternation, here `\b$` out of
    /// `\b$|\b$^`, leaving `\b$(?:|^)`.  It holds the no-op `(?:|^)`
    /// and is not one.  (A second pass would remove `(?:|^)`: the
    /// alternation `regex-syntax` builds is not revisited.)
    #[test]
    fn test_concat_with_a_no_op_member_is_kept() {
        assert_opt(r"(?:\b?\b$|\b$^)", r"\b$(?:|^)");
    }

    /// Expressions that match the empty string only where an assertion
    /// holds, or that consume bytes, are not no-ops.
    #[test]
    fn test_keep_conditional_empty_matches() {
        for pattern in [
            r"\bx",
            r"(?:\b|a)?x",
            r"(?:\b|a)*x",
            r"(?:\b|a){2,}x",
            r"(?:\b|a)x",
            r"(?:\b^)x",
            r"(?:\b|$)x",
            r"(?:a?\b)x",
            r"(?:\ba?)*x",
            r"a*\bx",
        ] {
            assert_opt(pattern, pattern);
        }
    }

    // ── Zero-width runs ──

    #[test]
    fn test_dedup_zero_width_runs() {
        for (input, expected) in [
            (r"\b\bx", r"\bx"),
            (r"x\b\b", r"x\b"),
            (r"^^^x", "^x"),
            (r"\b^\bx", r"\b^x"),
            (r"\b^\b^x", r"\b^x"),
            // The written `X(?:X)+` of a zero-width `X`: the `+` is reduced
            // to one `X` by the parser, the concatenation is flattened.
            (r"(?:\b^)(?:\b^)+x", r"\b^x"),
            (r"(?:\b^){2,}x", r"\b^x"),
            // Members are any zero-width expression, not only assertions.
            (r"(?:\b|$)(?:\b|$)x", r"(?:\b|$)x"),
            (r"(?:\b|$)\B(?:\b|$)x", r"(?:\b|$)\Bx"),
            // A no-op in the middle goes first, then the run is one.
            (r"\b(?:\b|)\bx", r"\bx"),
            // Each run is deduplicated on its own.
            (r"\b\ba\b\b", r"\ba\b"),
        ] {
            assert_opt(input, expected);
        }
    }

    /// Members of different runs, different members, and the same
    /// members in a different order are kept.
    #[test]
    fn test_keep_distinct_or_separated_zero_width() {
        for pattern in [
            r"\b\Bx",
            r"^$",
            r"\ba\bx",
            r"\b(?:a|)\bx",
            r"\b(?:a?)\bx",
            r"\b(?:a|\b)\bx",
            r"(?:a\b)(?:a\b)",
            r"(?m:^)^x",
            r"(?:\b|^)(?:^|\b)x",
        ] {
            assert_opt(pattern, pattern);
        }
    }

    /// A run of distinct zero-width members longer than the comparison
    /// window is left alone past the window, in linear time.
    #[test]
    fn test_dedup_zero_width_long_run() {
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
        // Two copies of eight distinct members, 20,000 times: within the
        // window, every second copy goes.
        let run: String = looks.concat().repeat(2);
        let pattern = format!("x{}x", run.repeat(20_000));
        let hir = opt(&pattern);
        let HirKind::Concat(subs) = hir.kind() else {
            panic!("expected a concatenation, got {hir:?}");
        };
        // `x`, the eight distinct members, `x`.
        assert_eq!(subs.len(), 10, "{hir:?}");
    }

    /// A member is compared with the last [`MAX_RUN_COMPARISONS`] members
    /// of its run: a repeat 16 members back goes, 17 back stays.
    #[test]
    fn test_dedup_zero_width_window() {
        const LOOKS: [&str; 8] = [
            r"\b",
            r"\B",
            "^",
            "$",
            "(?m:^)",
            "(?m:$)",
            r"\b{start}",
            r"\b{end}",
        ];
        // Distinct zero-width members that are not single looks, so that
        // there are more than 16: every alternation of two looks.
        let mut members = Vec::new();
        for (i, a) in LOOKS.iter().enumerate() {
            for b in &LOOKS[i + 1..] {
                members.push(format!("(?:{a}|{b})"));
            }
        }
        assert!(members.len() > MAX_RUN_COMPARISONS);
        for distinct in [MAX_RUN_COMPARISONS, MAX_RUN_COMPARISONS + 1] {
            let run = members[..distinct].concat();
            let pattern = format!("x{run}{}x", members[0]);
            let HirKind::Concat(subs) = opt(&pattern).into_kind() else {
                panic!("`{pattern}`: expected a concatenation");
            };
            let kept_repeat = distinct > MAX_RUN_COMPARISONS;
            assert_eq!(
                subs.len(),
                distinct + 2 + usize::from(kept_repeat),
                "`{pattern}`"
            );
        }
    }

    /// A grammar of zero-width expressions, wrapped in every quantifier,
    /// next to another and on both sides of a piece that may consume.  It
    /// mixes no-ops, members of runs and look-alikes that are neither.
    /// Only the patterns that `optimize` rewrites are returned.
    pub(crate) fn rewritten_zero_width_patterns() -> Vec<String> {
        const ATOMS: [&str; 11] = [
            r"\b",
            r"\B",
            "^",
            "$",
            "(?m:^)",
            "(?m:$)",
            r"\b{start}",
            r"\b{end}",
            r"\b^",
            r"(?:\b|$)",
            r"(?:\b|a)",
        ];
        const WRAPS: [&str; 9] = [
            "{}",
            "(?:{})?",
            "(?:{})*",
            "(?:{})+",
            "(?:{}){2,}",
            "(?:{}|)",
            "(?:{}){0,3}",
            "(?:{}|a)",
            "(?:{})(?:{})+",
        ];
        let mut items: Vec<String> = ["a", " ", "a?", ""].map(String::from).into();
        for atom in ATOMS {
            for wrap in WRAPS {
                items.push(wrap.replace("{}", atom));
            }
        }
        let mut patterns = Vec::new();
        for x in &items {
            for y in &items {
                patterns.push(format!("{x}{y}"));
            }
            // Two runs apart: a run ends at a piece that may consume.
            for middle in ["a", "a?", "(?:a|)", " *"] {
                for atom in ATOMS {
                    patterns.push(format!("{x}{middle}{atom}"));
                }
            }
        }
        patterns.retain(|pattern| opt(pattern) != raw(pattern));
        // Most patterns hold a no-op or a duplicate; the tests must reach them.
        assert!(
            patterns.len() > 5000,
            "only {} patterns were rewritten",
            patterns.len()
        );
        patterns
    }

    /// Every haystack over `a`, space and `\n` up to length 4.
    pub(crate) fn small_haystacks() -> Vec<Vec<u8>> {
        let mut haystacks: Vec<Vec<u8>> = vec![Vec::new()];
        let mut level: Vec<Vec<u8>> = vec![Vec::new()];
        for _ in 0..4 {
            level = level
                .iter()
                .flat_map(|h| {
                    b"a \n".iter().map(move |&b| {
                        let mut h = h.clone();
                        h.push(b);
                        h
                    })
                })
                .collect();
            haystacks.extend(level.iter().cloned());
        }
        haystacks
    }

    /// Soundness against an independent oracle: every rewritten pattern of
    /// [`rewritten_zero_width_patterns`] is printed back after optimization
    /// and both are run by the `regex` crate on [`small_haystacks`],
    /// searched and matched whole.  `lib.rs` runs every engine on them.
    #[test]
    fn test_zero_width_rewrites_match_the_oracle() {
        let haystacks = small_haystacks();
        for pattern in &rewritten_zero_width_patterns() {
            let optimized = opt(pattern);
            let printed = optimized.to_string();
            for (original, rewritten) in [
                (format!("(?s-u){pattern}"), printed.clone()),
                (format!("(?s-u)^(?:{pattern})$"), format!("^(?:{printed})$")),
            ] {
                let original = regex::bytes::Regex::new(&original)
                    .unwrap_or_else(|e| panic!("`{original}`: {e}"));
                let rewritten = regex::bytes::Regex::new(&rewritten)
                    .unwrap_or_else(|e| panic!("`{rewritten}` from `{pattern}`: {e}"));
                for h in &haystacks {
                    assert_eq!(
                        original.is_match(h),
                        rewritten.is_match(h),
                        "`{original}` vs `{rewritten}` on {:?}",
                        String::from_utf8_lossy(h)
                    );
                }
            }
        }
    }
}
