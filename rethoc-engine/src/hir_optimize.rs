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
//!
//! # Optimal subtrees are moved, not rebuilt
//!
//! Most of a pattern needs none of the rules: 85% of the corpus patterns
//! come out unchanged, and the others mostly only lose capture groups.
//! Rebuilding a node costs allocations (`regex-syntax` boxes the
//! properties of every `Hir`, and its smart constructors copy their
//! input), so the pass first walks the tree by reference and records which
//! subtrees the rewrite would give back unchanged
//! ([`HirOptimizer::analyze`]).  The rewrite moves those into its result
//! as they are and rebuilds only the nodes above the ones that change.

use std::hash::{BuildHasher, Hash, Hasher};

use hashbrown::HashTable;
use regex_syntax::hir::{Class, Hir, HirKind, Repetition};

/// Optimize an HIR tree by stripping captures, collapsing nested
/// quantifiers, deduplicating alternation branches, dropping zero-width
/// no-ops and deduplicating zero-width runs.
pub(crate) fn optimize(hir: Hir) -> Hir {
    HirOptimizer::new().optimize(hir)
}

/// One run of [`optimize`]: which subtrees of the input are already
/// optimal, and the buffers of the alternation deduplication, kept from
/// one alternation to the next.
struct HirOptimizer {
    /// Per node of the input tree, in pre-order: the number of nodes of
    /// its subtree when it is optimal (the rewrite would give it back
    /// unchanged), 0 when it is not.
    optimal: Vec<usize>,
    /// The entry of `optimal` of the next node the rewrite reaches.
    next: usize,
    /// The first occurrences among the branches of one alternation, as
    /// `(hash, index of the branch)`.
    branches: HashTable<(u64, usize)>,
    /// Per branch of the alternation being deduplicated: whether it equals
    /// an earlier branch.
    duplicate: Vec<bool>,
    /// Hashes the branches.  Seeded at random, so a pattern cannot be built
    /// to make every branch collide.
    hasher: ahash::RandomState,
    /// Rewrite every node, whatever the analysis found: the reference the
    /// analysis is tested against.
    #[cfg(test)]
    rewrite_all: bool,
    /// Comparisons of two branches made by [`Self::mark_repeats`].
    #[cfg(test)]
    branch_comparisons: usize,
}

impl HirOptimizer {
    fn new() -> Self {
        HirOptimizer {
            optimal: Vec::new(),
            next: 0,
            branches: HashTable::new(),
            duplicate: Vec::new(),
            hasher: ahash::RandomState::new(),
            #[cfg(test)]
            rewrite_all: false,
            #[cfg(test)]
            branch_comparisons: 0,
        }
    }

    /// [`optimize`] `hir`.
    fn optimize(&mut self, hir: Hir) -> Hir {
        self.optimal.clear();
        self.analyze(&hir);
        #[cfg(test)]
        if self.rewrite_all {
            self.optimal.fill(0);
        }
        self.next = 0;
        let hir = self.rewrite(hir);
        debug_assert_eq!(self.next, self.optimal.len(), "every node reached");
        hir
    }

    /// Record in `optimal`, for `hir` and every node below it in
    /// pre-order, whether the rewrite would give it back unchanged, and
    /// return that for `hir`.
    ///
    /// A node is optimal when its children are and no rule applies to it.
    /// The rules are checked on the node as it is, which is what the
    /// rewrite sees when every child comes back unchanged: the smart
    /// constructors rebuild a node `regex-syntax` built from the same
    /// children as it was.  Every child is analysed, optimal or not, since
    /// the rewrite reads the entry of each node it reaches.
    ///
    /// Marking optimal a node that the rewrite would change would leave a
    /// capture group or a redundancy in place; missing an optimal node only
    /// rebuilds it for nothing.  `test_analysis_agrees_with_full_rewrite`
    /// checks both on the corpora.
    fn analyze(&mut self, hir: &Hir) -> bool {
        let at = self.optimal.len();
        self.optimal.push(0);
        let optimal = match hir.kind() {
            HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) | HirKind::Look(_) => true,
            HirKind::Capture(cap) => {
                self.analyze(&cap.sub);
                false
            }
            HirKind::Repetition(rep) => {
                self.analyze(&rep.sub) && !collapses(rep.min, rep.max, &rep.sub)
            }
            HirKind::Concat(subs) => self.analyze_all(subs) && !has_zero_width_repeat(subs),
            HirKind::Alternation(subs) => {
                self.analyze_all(subs) && !self.has_duplicate_branch(subs)
            }
        } && !is_zero_width_no_op(hir);
        if optimal {
            self.optimal[at] = self.optimal.len() - at;
        }
        optimal
    }

    /// [`analyze`](Self::analyze) every node of `subs`; whether all are
    /// optimal.
    fn analyze_all(&mut self, subs: &[Hir]) -> bool {
        let mut all = true;
        for sub in subs {
            // Not `Iterator::all`, which stops at the first non-optimal child:
            // the rewrite reads the entries of every child.
            all &= self.analyze(sub);
        }
        all
    }

    /// `hir` optimized: moved as it is when the analysis found it optimal,
    /// rebuilt otherwise.  Reaches the nodes in the order
    /// [`analyze`](Self::analyze) recorded them.
    fn rewrite(&mut self, hir: Hir) -> Hir {
        let size = self.optimal[self.next];
        if size > 0 {
            self.next += size;
            return hir;
        }
        self.next += 1;
        drop_zero_width_no_op(self.rewrite_node(hir))
    }

    /// One node of [`rewrite`](Self::rewrite), its children optimized
    /// first.
    fn rewrite_node(&mut self, hir: Hir) -> Hir {
        match hir.into_kind() {
            // Leaf nodes — always optimal, rebuilt only with `rewrite_all`.
            HirKind::Empty => Hir::empty(),
            HirKind::Literal(lit) => Hir::literal(lit.0),
            HirKind::Class(cls) => Hir::class(cls),
            HirKind::Look(look) => Hir::look(look),

            // Strip captures — our engine ignores capture groups.
            HirKind::Capture(cap) => self.rewrite(*cap.sub),

            // Concatenation — optimize the children, flatten them and drop
            // repeated zero-width members, then build it once.
            HirKind::Concat(subs) => {
                let mut members = ConcatMembers::with_capacity(subs.len());
                for sub in subs {
                    members.push(self.rewrite(sub));
                }
                members.finish()
            }

            // Alternation — optimize the children, flatten them as
            // `Hir::alternation` would, so that a branch is also compared
            // with those of a child alternation, deduplicate, build.
            HirKind::Alternation(subs) => {
                let mut branches = Vec::with_capacity(subs.len());
                for sub in subs {
                    let sub = self.rewrite(sub);
                    if !matches!(sub.kind(), HirKind::Alternation(_)) {
                        branches.push(sub);
                        continue;
                    }
                    let HirKind::Alternation(inner) = sub.into_kind() else {
                        unreachable!("checked above");
                    };
                    branches.extend(inner);
                }
                self.dedup_branches(&mut branches);
                Hir::alternation(branches)
            }

            // Repetition — optimize sub, then try to collapse nested
            // quantifiers.
            HirKind::Repetition(rep) => {
                let sub = self.rewrite(*rep.sub);
                collapse_repetition(rep.min, rep.max, rep.greedy, sub)
            }
        }
    }

    /// Remove duplicate branches from an alternation in place.
    ///
    /// Uses `Hir`'s `PartialEq` to detect equal sub-trees.  Preserves the
    /// first occurrence of each unique branch and the relative order.
    fn dedup_branches(&mut self, subs: &mut Vec<Hir>) {
        if self.mark_repeats(subs, false) {
            let mut duplicate = self.duplicate.iter();
            subs.retain(|_| !*duplicate.next().expect("a flag per branch"));
        }
    }

    /// Whether two branches of `subs` are equal, by the same test as
    /// [`dedup_branches`](Self::dedup_branches).
    fn has_duplicate_branch(&mut self, subs: &[Hir]) -> bool {
        self.mark_repeats(subs, true)
    }

    /// Set `duplicate[i]` for each branch `subs[i]` equal to an earlier
    /// one, and return whether there is one; with `first_only`, stop at
    /// the first.
    ///
    /// Up to [`MAX_PAIRWISE_BRANCHES`] branches, each is compared with the
    /// earlier ones ([`Self::equals_earlier`]).  Wider alternations go
    /// through a hash table ([`Self::is_repeat`]), so that they cost time
    /// linear in their size (Bug 85): comparing each branch with every
    /// earlier one took minutes on a pattern of 200,000 branches, before
    /// the compile limit rejected it.  Nested alternations hash their
    /// branches again at each level: time O(size × depth), the depth
    /// bounded by the parser's nesting limit.
    fn mark_repeats(&mut self, subs: &[Hir], first_only: bool) -> bool {
        self.duplicate.clear();
        let pairwise = subs.len() <= MAX_PAIRWISE_BRANCHES;
        if !pairwise {
            self.clear_branches(subs.len());
        }
        let mut found = false;
        for i in 0..subs.len() {
            let repeat = if pairwise {
                self.equals_earlier(subs, i)
            } else {
                self.is_repeat(subs, i)
            };
            self.duplicate.push(repeat);
            if repeat {
                found = true;
                if first_only {
                    break;
                }
            }
        }
        found
    }

    /// Whether `subs[i]` equals an earlier branch of `subs`, compared with
    /// those that are not repeats themselves (`duplicate`).
    fn equals_earlier(&mut self, subs: &[Hir], i: usize) -> bool {
        for j in 0..i {
            if self.duplicate[j] {
                continue;
            }
            #[cfg(test)]
            {
                self.branch_comparisons += 1;
            }
            if subs[j] == subs[i] {
                return true;
            }
        }
        false
    }

    /// Empty `branches`, with room for the `n` branches of an alternation:
    /// growing it step by step would rehash the branches met so far.
    /// `clear` takes time in the capacity of the table, so one that a much
    /// wider alternation grew is replaced instead: a small alternation does
    /// not pay for the widest one of the pattern.
    fn clear_branches(&mut self, n: usize) {
        if self.branches.capacity() > 4 * n {
            self.branches = HashTable::with_capacity(n);
        } else {
            self.branches.clear();
            self.branches.reserve(n, |&(h, _)| h);
        }
    }

    /// Whether `subs[i]` equals one of the branches of `subs` this method
    /// met since `branches` was cleared, recording it if not.
    fn is_repeat(&mut self, subs: &[Hir], i: usize) -> bool {
        let mut hasher = self.hasher.build_hasher();
        structural_hash(&subs[i], &mut hasher);
        let hash = hasher.finish();
        let same = |&(h, j): &(u64, usize)| {
            #[cfg(test)]
            if h == hash {
                self.branch_comparisons += 1;
            }
            h == hash && subs[j] == subs[i]
        };
        if self.branches.find(hash, same).is_some() {
            return true;
        }
        self.branches.insert_unique(hash, (hash, i), |&(h, _)| h);
        false
    }
}

/// Alternations of at most this many branches are deduplicated by
/// comparing each branch with the earlier ones, without hashing: two
/// different branches usually differ at their first node, where hashing
/// goes through every branch whole, at every level of nested alternations.
/// At most 120 comparisons; past that, a hash table keeps the time linear.
const MAX_PAIRWISE_BRANCHES: usize = 16;

/// Build a `Hir::repetition` from parts, attempting to collapse
/// nested quantifiers first.
///
/// If `sub` is itself a repetition and both inner and outer are
/// unbounded quantifiers (`?`, `*`, `+`), collapse them:
///
/// - Both `min ≥ 1` → `+`  (at least one match required on both levels)
/// - Otherwise → `*`        (zero matches possible on at least one level)
fn collapse_repetition(outer_min: u32, outer_max: Option<u32>, greedy: bool, sub: Hir) -> Hir {
    if collapses(outer_min, outer_max, &sub)
        && let HirKind::Repetition(inner_rep) = sub.kind()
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

/// Whether the quantifier `(outer_min, outer_max)` on `sub` collapses
/// with it ([`collapse_repetition`]): both are `?`, `*` or `+`.
fn collapses(outer_min: u32, outer_max: Option<u32>, sub: &Hir) -> bool {
    is_simple_quantifier(outer_min, outer_max)
        && matches!(sub.kind(), HirKind::Repetition(inner)
            if is_simple_quantifier(inner.min, inner.max))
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

/// Whether `hir` is a zero-width no-op other than the empty expression
/// itself: it matches only the empty string, and matches it everywhere,
/// so it matches exactly what the empty expression does.
fn is_zero_width_no_op(hir: &Hir) -> bool {
    !matches!(hir.kind(), HirKind::Empty) && is_zero_width(hir) && matches_empty_everywhere(hir)
}

/// `hir`, or the empty expression when `hir` is a zero-width no-op.
fn drop_zero_width_no_op(hir: Hir) -> Hir {
    if is_zero_width_no_op(&hir) {
        Hir::empty()
    } else {
        hir
    }
}

/// At most this many earlier members of a zero-width run are compared
/// with a new one, so that a long run of distinct assertions costs time
/// linear in its length.  Missing a duplicate only leaves it in place.
const MAX_RUN_COMPARISONS: usize = 16;

/// The members of a concatenation being rebuilt from its optimized
/// children: flattened, without empty members, and with every zero-width
/// member equal to an earlier one of its run (consecutive zero-width
/// members) dropped.
///
/// Dropping the repeats is sound because each member of a run only
/// matches the empty string, at the one position the run is at: the run
/// matches there when every member does, whatever their order, and a
/// member that is already in it adds no condition.  The first occurrences
/// keep their order.
///
/// Flattening and dropping the empty members is what `Hir::concat` does
/// first, so the runs are those of its result, and it is called once, on
/// the members kept.  Its merging of adjacent literals does not change the
/// runs: a literal ends one, and a run never loses its first member, so no
/// literals become adjacent.
struct ConcatMembers {
    members: Vec<Hir>,
    /// Index in `members` of the first member of the current run.
    run_start: usize,
}

impl ConcatMembers {
    fn with_capacity(capacity: usize) -> Self {
        ConcatMembers {
            members: Vec::with_capacity(capacity),
            run_start: 0,
        }
    }

    /// Add `sub`, or its members if it is a concatenation.  `regex-syntax`
    /// builds no concatenation that holds one, so one level is enough.
    fn push(&mut self, sub: Hir) {
        if !matches!(sub.kind(), HirKind::Concat(_)) {
            self.push_member(sub);
            return;
        }
        let HirKind::Concat(members) = sub.into_kind() else {
            unreachable!("checked above");
        };
        for member in members {
            self.push_member(member);
        }
    }

    /// Add `sub`, unless it is empty or repeats a member of its run.
    fn push_member(&mut self, sub: Hir) {
        if matches!(sub.kind(), HirKind::Empty) {
            return;
        }
        if !is_zero_width(&sub) {
            self.members.push(sub);
            self.run_start = self.members.len();
        } else if !run_has(&self.members[self.run_start..], &sub) {
            self.members.push(sub);
        }
    }

    /// The concatenation of the members kept.
    fn finish(self) -> Hir {
        Hir::concat(self.members)
    }
}

/// Whether the members of a concatenation hold a zero-width
/// sub-expression that [`ConcatMembers`] drops: one equal to an earlier
/// member of its run, within [`MAX_RUN_COMPARISONS`].
fn has_zero_width_repeat(subs: &[Hir]) -> bool {
    let mut start = 0;
    subs.iter().enumerate().any(|(i, sub)| {
        if is_zero_width(sub) {
            run_has(&subs[start..i], sub)
        } else {
            start = i + 1;
            false
        }
    })
}

/// Whether `run` holds `sub`, looking at its last
/// [`MAX_RUN_COMPARISONS`] members only.
fn run_has(run: &[Hir], sub: &Hir) -> bool {
    run.iter().rev().take(MAX_RUN_COMPARISONS).any(|r| r == sub)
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
    use super::*;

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

    /// A capture group that goes leaves an alternation inside another,
    /// which is flattened before the repeats are found: the branches of
    /// both are compared.
    #[test]
    fn test_dedup_alternation_across_captures() {
        assert_opt("ab|(ab|cd)", "ab|cd");
        assert_opt("(ab|cd)|ab", "ab|cd");
        assert_opt("(ab|cd)|(cd|ef)", "ab|cd|ef");
        assert_opt("x(?:ab|(cd|ab))", "x(?:ab|cd)");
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
    /// branches only when their 64-bit hashes collide: comparing each
    /// branch with every earlier one made 10^10 comparisons.
    #[test]
    fn test_dedup_wide_alternation() {
        const DISTINCT: usize = 100_000;
        let branch = |i: usize| Hir::literal(format!("x{i:06}y").into_bytes());
        let mut subs: Vec<Hir> = (0..DISTINCT).chain(0..DISTINCT).map(branch).collect();
        let mut optimizer = HirOptimizer::new();
        optimizer.dedup_branches(&mut subs);
        let comparisons = optimizer.branch_comparisons;
        assert_eq!(subs.len(), DISTINCT);
        assert!(subs.iter().enumerate().all(|(i, sub)| *sub == branch(i)));
        assert!(
            (DISTINCT..2 * DISTINCT).contains(&comparisons),
            "{comparisons} comparisons"
        );
    }

    /// Up to [`MAX_PAIRWISE_BRANCHES`] branches, each branch is compared
    /// with every earlier one; one more, and only the repeat is compared,
    /// with its first occurrence, through the hash table.  The repeat is
    /// dropped either way.
    #[test]
    fn test_dedup_pairwise_up_to_the_threshold() {
        let branch = |i: usize| Hir::literal(format!("b{i:02}").into_bytes());
        for n in [MAX_PAIRWISE_BRANCHES, MAX_PAIRWISE_BRANCHES + 1] {
            // `n - 1` distinct branches, then the first one again.
            let mut subs: Vec<Hir> = (0..n - 1).chain([0]).map(branch).collect();
            let mut optimizer = HirOptimizer::new();
            optimizer.dedup_branches(&mut subs);
            assert_eq!(subs, (0..n - 1).map(branch).collect::<Vec<_>>(), "{n}");
            let pairwise = (n - 2) * (n - 1) / 2 + 1;
            let expected = if n <= MAX_PAIRWISE_BRANCHES {
                pairwise
            } else {
                1
            };
            assert_eq!(optimizer.branch_comparisons, expected, "{n} branches");
        }
    }

    // ── Optimal subtrees ──

    /// `hir` optimized with every node rebuilt, whatever the analysis says.
    fn rewrite_all(hir: Hir) -> Hir {
        let mut optimizer = HirOptimizer::new();
        optimizer.rewrite_all = true;
        optimizer.optimize(hir)
    }

    /// Patterns for the rules that the corpora and the zero-width grammar
    /// reach rarely or not at all.
    const RULE_PATTERNS: [&str; 24] = [
        "(a)",
        "((a))",
        "(a)(b)",
        "(a){3}",
        "(a?)?",
        "(a+)+",
        "((a*)*)*",
        "(a{2,4})+",
        "(?:a+)*",
        "(?:a{2,4})+",
        "ab|ab|cd",
        "(||||a)",
        "a|a|a",
        "ab|cd|ab|ef|cd|gh|ab",
        "ab|(ab|cd)",
        "x(?:ab|(?:ab)?)",
        r"\b(\b)x",
        r"(?:\b?\b$|\b$^)",
        "(?:)?",
        "x(?:(?:)?y)*",
        r"[^\x00-\xff]",
        r"(?u:[^\x00-\x{10FFFF}])",
        // A repeat far apart, compared pairwise (16 branches) and through
        // the hash table (17 branches, `MAX_PAIRWISE_BRANCHES`).
        "b00|b01|b02|b03|b04|b05|b06|b07|b08|b09|b10|b11|b12|b13|b14|b00",
        "b00|b01|b02|b03|b04|b05|b06|b07|b08|b09|b10|b11|b12|b13|b14|b15|b00",
    ];

    /// Skipping the subtrees the analysis finds optimal gives what
    /// rebuilding every node gives, on the corpora, the zero-width grammar
    /// and [`RULE_PATTERNS`].  On the corpora, the analysis also finds every
    /// pattern optimal that comes out unchanged, so that it misses nothing
    /// it could skip.
    #[test]
    fn test_analysis_agrees_with_full_rewrite() {
        let corpus: Vec<String> = ["et-open", "owasp-crs", "snort-community"]
            .into_iter()
            .flat_map(crate::test_corpus::corpus_patterns)
            .collect();
        let others = zero_width_patterns()
            .into_iter()
            .chain(RULE_PATTERNS.map(String::from));
        let mut unchanged = 0;
        for (pattern, in_corpus) in corpus
            .into_iter()
            .map(|p| (p, true))
            .chain(others.map(|p| (p, false)))
        {
            let Ok(hir) = crate::parse_hir_raw(&pattern) else {
                continue;
            };
            let expected = rewrite_all(hir.clone());
            assert_eq!(optimize(hir.clone()), expected, "`{pattern}`");
            if in_corpus {
                let optimal = HirOptimizer::new().analyze(&hir);
                assert_eq!(optimal, expected == hir, "`{pattern}`: analysis");
                unchanged += usize::from(optimal);
            }
        }
        // 85% of them.
        assert!(unchanged > 5000, "only {unchanged} optimal patterns");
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

    /// The patterns of [`zero_width_patterns`] that `optimize` rewrites.
    pub(crate) fn rewritten_zero_width_patterns() -> Vec<String> {
        let mut patterns = zero_width_patterns();
        patterns.retain(|pattern| opt(pattern) != raw(pattern));
        // Most patterns hold a no-op or a duplicate; the tests must reach them.
        assert!(
            patterns.len() > 5000,
            "only {} patterns were rewritten",
            patterns.len()
        );
        patterns
    }

    /// A grammar of zero-width expressions, wrapped in every quantifier,
    /// next to another and on both sides of a piece that may consume.  It
    /// mixes no-ops, members of runs and look-alikes that are neither.
    fn zero_width_patterns() -> Vec<String> {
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
