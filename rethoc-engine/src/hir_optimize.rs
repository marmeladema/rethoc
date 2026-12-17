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
//!    time linear in the size of the alternation.  An alternation inside
//!    another, through capture groups that go, is deduplicated with it:
//!    `ab|(ab|cd)` → `ab|cd`.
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
//!    to `X`.  Every repeat goes, in time linear in the length of the
//!    run: a long run is deduplicated through a hash table, as a wide
//!    alternation is.
//!
//! 6. **Take zero-width laps out of unbounded loops** — a lap of a loop
//!    that consumes nothing adds no byte, and only tests the position
//!    again.  An unbounded loop whose body is an alternation of branches
//!    that only match the empty string (`Z`), branches that consume on
//!    every path (`P`) and `X{0,k}` of a consuming `X` (`X` in `P`, the
//!    empty string in `Z`) becomes a loop over `P`, where `X{1,k}` is `X`
//!    too: `(?:\b|a)*` → `a*`, `(?:\B|a)+` → `(?:a+|\B)`, `(?:a?){2,}` →
//!    `a*`, `(?:\b|a{0,2}|b)+` → `(?:a|b)*`.  Where `Z` is not used, a
//!    branch of zero-width parts and one `X{0,k}` goes to `P` with
//!    `X{1,k}`: `(?:a?\b)*` → `(?:a\b)*`.  A branch that is a sequence of
//!    parts that all match the empty string everywhere stands for its
//!    parts: `(?:a?b?)*` → `(?:a|b)*`.  The loop then has no zero-width
//!    cycle, which the counting engines reject.  Left as written: bounded
//!    loops, which the builder may unroll; `{n,}` with `n >= 2` when `Z`
//!    holds only where an assertion does (`(?:\b|a){2,}`); a guarded
//!    branch where `Z` is used (`(?:a?\b)+`); any other branch that can
//!    match empty (`(?:a?\ba?)*`).  Proof and measurements:
//!    `plans/zero-width-repeats.md`.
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
/// no-ops, deduplicating zero-width runs and taking zero-width laps out of
/// unbounded loops.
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
    /// The analysis's table of the first occurrences among the branches of
    /// one alternation, as `(hash, index of the branch)`.  The rewrite uses
    /// it too, once the analysis is done, to deduplicate the consuming
    /// branches of a loop ([`Self::without_repeats`]).
    branches: HashTable<(u64, usize)>,
    /// Hashes the branches.  Seeded at random, so a pattern cannot be built
    /// to make every branch collide.
    hasher: ahash::RandomState,
    /// The branches of the open alternation chains, outermost first.
    ///
    /// A chain is an alternation being rewritten together with the
    /// alternations among its branches, inside capture groups or not, at
    /// any depth: their branches become its own, each added once, and one
    /// alternation is built from all of them, the one `Hir::alternation`
    /// would have flattened them into.  Deduplicating each nested
    /// alternation, then the one around it, would go through the branches
    /// of the innermost once per level.  A chain owns the entries from the
    /// index where it started.  One opened inside a branch (an alternation
    /// in a concatenation or a repetition) is closed before the branch is
    /// added, so the open chains are nested and the last one owns the last
    /// entries.
    ///
    /// An alternation that only a rule leaves, such as `\b?(?:ab|cd)` once
    /// the no-op goes, is closed as a chain of its own before the rule
    /// applies: its branches are added again to the chain around it, so
    /// levels nested that way still cost O(size × depth).
    chain: Vec<Hir>,
    /// Whether the innermost open chain keeps its branches in
    /// `chain_table`: from its first branch when one of its alternations
    /// has more than [`MAX_PAIRWISE_BRANCHES`] branches, else from its
    /// branch past [`MAX_PAIRWISE_BRANCHES`]; compared one by one before.
    /// Saved around a chain opened inside a branch.
    chain_hashed: bool,
    /// Per entry of `chain`: its hash ([`Self::chain_hash`]) when its chain
    /// is hashed, 0 before.
    chain_hashes: Vec<u64>,
    /// The branches of the hashed chains, as `(hash, index in chain)`.
    chain_table: HashTable<(u64, usize)>,
    /// Rewrite every node, whatever the analysis found: the reference the
    /// analysis is tested against.
    #[cfg(test)]
    rewrite_all: bool,
    /// Comparisons of two branches made to find the repeats.
    #[cfg(test)]
    branch_comparisons: usize,
    /// Branches hashed to find the repeats.
    #[cfg(test)]
    branches_hashed: usize,
}

impl HirOptimizer {
    fn new() -> Self {
        HirOptimizer {
            optimal: Vec::new(),
            next: 0,
            branches: HashTable::new(),
            hasher: ahash::RandomState::new(),
            chain: Vec::new(),
            chain_hashed: false,
            chain_hashes: Vec::new(),
            chain_table: HashTable::new(),
            #[cfg(test)]
            rewrite_all: false,
            #[cfg(test)]
            branch_comparisons: 0,
            #[cfg(test)]
            branches_hashed: 0,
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
        debug_assert!(
            self.chain.is_empty()
                && self.chain_hashes.is_empty()
                && self.chain_table.is_empty()
                && !self.chain_hashed,
            "every chain closed"
        );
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
                self.analyze(&rep.sub)
                    && !collapses(rep.min, rep.max, &rep.sub)
                    && zero_width_laps(rep.min, rep.max, &rep.sub).is_none()
            }
            HirKind::Concat(subs) => self.analyze_all(subs) && !self.has_zero_width_repeat(subs),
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
                    let sub = self.rewrite(sub);
                    members.push(sub, &self.hasher);
                }
                #[cfg(test)]
                {
                    self.branch_comparisons += members.comparisons;
                }
                members.finish()
            }

            // Alternation — a chain: the optimized branches, those of the
            // alternations among them included, each added once, then one
            // `Hir::alternation`.
            HirKind::Alternation(subs) => {
                let start = self.chain.len();
                let outer_hashed = std::mem::replace(&mut self.chain_hashed, false);
                self.collect_branches(subs, start);
                let hir = self.close_chain(start);
                self.chain_hashed = outer_hashed;
                hir
            }

            // Repetition — optimize sub, take the zero-width laps out of an
            // unbounded loop, and collapse nested quantifiers.
            HirKind::Repetition(rep) => {
                let sub = self.rewrite(*rep.sub);
                self.without_zero_width_laps(rep.min, rep.max, rep.greedy, sub)
            }
        }
    }

    /// Add the branches `subs` of an alternation, a level of the chain that
    /// started at `start` ([`Self::collect_branch`]), and tell what they
    /// are.  A level that is a zero-width no-op adds one empty branch
    /// instead, as [`drop_zero_width_no_op`] would once the level is built.
    fn collect_branches(&mut self, subs: Vec<Hir>, start: usize) -> Level {
        let from = self.chain.len();
        self.reserve_branches(subs.len(), start);
        let mut level = Level::NONE;
        for sub in subs {
            self.collect_branch(sub, start, &mut level);
        }
        if level.is_no_op() {
            self.forget_branches(from);
            self.chain.truncate(from);
            self.add_branch(Hir::empty(), start);
        }
        level
    }

    /// Add `sub`, a branch of an alternation of the chain that started at
    /// `start`, optimized.  A capture group goes; an alternation, as
    /// written or once optimized, adds its branches instead.  Reaches the
    /// nodes in the order of [`analyze`](Self::analyze), like
    /// [`rewrite`](Self::rewrite).  `level` gets the branches `sub` stands
    /// for, before any is found equal to an earlier one.
    fn collect_branch(&mut self, sub: Hir, start: usize, level: &mut Level) {
        let size = self.optimal[self.next];
        match sub.kind() {
            HirKind::Capture(_) => {
                debug_assert_eq!(size, 0, "a capture group is never optimal");
                self.next += 1;
                let HirKind::Capture(cap) = sub.into_kind() else {
                    unreachable!("matched above");
                };
                self.collect_branch(*cap.sub, start, level);
            }
            HirKind::Alternation(_) if size == 0 => {
                self.next += 1;
                let HirKind::Alternation(subs) = sub.into_kind() else {
                    unreachable!("matched above");
                };
                let inner = self.collect_branches(subs, start);
                *level = level.join(inner);
            }
            _ => {
                let sub = self.rewrite(sub);
                *level = level.with(&sub);
                if !matches!(sub.kind(), HirKind::Alternation(_)) {
                    self.add_branch(sub, start);
                    return;
                }
                // An optimal alternation, moved, or one that a rule left
                // (`\b?(?:ab|cd)` is `ab|cd`).
                let HirKind::Alternation(branches) = sub.into_kind() else {
                    unreachable!("checked above");
                };
                self.reserve_branches(branches.len(), start);
                for branch in branches {
                    self.add_branch(branch, start);
                }
            }
        }
    }

    /// Make room for the `n` branches of an alternation in the chain that
    /// started at `start`.  Past [`MAX_PAIRWISE_BRANCHES`] of them, the
    /// chain is hashed now rather than once it has compared that many.
    fn reserve_branches(&mut self, n: usize, start: usize) {
        self.chain.reserve(n);
        self.chain_hashes.reserve(n);
        if n > MAX_PAIRWISE_BRANCHES {
            self.chain_table.reserve(n, |&(h, _)| h);
            self.hash_chain(start);
        }
    }

    /// Add `branch` to the chain that started at `start`, unless it equals
    /// one of the chain's branches already: compared with each of them up
    /// to [`MAX_PAIRWISE_BRANCHES`] of them, then looked up in
    /// `chain_table`.
    fn add_branch(&mut self, branch: Hir, start: usize) {
        if !self.chain_hashed {
            let owned = &self.chain[start..];
            if owned.len() < MAX_PAIRWISE_BRANCHES {
                let (_compared, found) = compare_each(owned, &branch);
                #[cfg(test)]
                {
                    self.branch_comparisons += _compared;
                }
                if !found {
                    self.chain.push(branch);
                    self.chain_hashes.push(0);
                }
                return;
            }
            self.hash_chain(start);
        }
        let hash = self.chain_hash(&branch, start);
        #[cfg(test)]
        {
            self.branches_hashed += 1;
        }
        let chain = &self.chain;
        let same = |&(h, j): &(u64, usize)| {
            #[cfg(test)]
            if h == hash {
                self.branch_comparisons += 1;
            }
            h == hash && j >= start && chain[j] == branch
        };
        if self.chain_table.find(hash, same).is_some() {
            return;
        }
        let index = self.chain.len();
        self.chain_table
            .insert_unique(hash, (hash, index), |&(h, _)| h);
        self.chain.push(branch);
        self.chain_hashes.push(hash);
    }

    /// Put the branches of the chain that started at `start` in
    /// `chain_table`, and its next ones as they come.
    fn hash_chain(&mut self, start: usize) {
        if self.chain_hashed {
            return;
        }
        self.chain_hashed = true;
        self.chain_table
            .reserve(self.chain.len() - start + 1, |&(h, _)| h);
        for index in start..self.chain.len() {
            let hash = self.chain_hash(&self.chain[index], start);
            self.chain_table
                .insert_unique(hash, (hash, index), |&(h, _)| h);
            self.chain_hashes[index] = hash;
        }
        #[cfg(test)]
        {
            self.branches_hashed += self.chain.len() - start;
        }
    }

    /// The hash of `branch` in the chain that started at `start`.  The
    /// start is mixed in, so that the equal branches of nested chains,
    /// which the lookup has to skip, do not share a slot: an odd constant,
    /// so that the chains open at once, which start apart, mix apart.
    fn chain_hash(&self, branch: &Hir, start: usize) -> u64 {
        hash_branch(&self.hasher, branch) ^ (start as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }

    /// Take the branches of `chain` from index `from` out of `chain_table`
    /// and `chain_hashes`, leaving them in `chain`.  They are the last
    /// branches of the innermost chain, in the table when it is hashed.
    fn forget_branches(&mut self, from: usize) {
        if self.chain_hashed && from < self.chain.len() {
            // `clear` takes time in the capacity of the table: only when
            // the branches fill a good part of it, and are all of them.
            if from == 0 && self.chain.len() * 4 >= self.chain_table.capacity() {
                self.chain_table.clear();
            } else {
                for (index, &hash) in self.chain_hashes.iter().enumerate().skip(from) {
                    let Ok(entry) = self.chain_table.find_entry(hash, |&(_, j)| j == index) else {
                        unreachable!("every branch of a hashed chain is in the table");
                    };
                    entry.remove();
                }
            }
        }
        self.chain_hashes.truncate(from);
    }

    /// The alternation of the branches of the chain that started at
    /// `start`, which they leave.
    fn close_chain(&mut self, start: usize) -> Hir {
        self.forget_branches(start);
        let branches = if start == 0 {
            std::mem::take(&mut self.chain)
        } else {
            self.chain.drain(start..).collect()
        };
        Hir::alternation(branches)
    }

    /// Whether two branches of `subs` are equal.
    ///
    /// Up to [`MAX_PAIRWISE_BRANCHES`] branches, each is compared with the
    /// earlier ones.  Wider alternations go through a hash table
    /// ([`Self::is_repeat`]), so that they cost time linear in their size
    /// (Bug 85): comparing each branch with every earlier one took minutes
    /// on a pattern of 200,000 branches, before the compile limit rejected
    /// it.
    fn has_duplicate_branch(&mut self, subs: &[Hir]) -> bool {
        if subs.len() <= MAX_PAIRWISE_BRANCHES {
            return (1..subs.len()).any(|i| {
                let (_compared, found) = compare_each(&subs[..i], &subs[i]);
                #[cfg(test)]
                {
                    self.branch_comparisons += _compared;
                }
                found
            });
        }
        self.clear_branches(subs.len());
        (0..subs.len()).any(|i| self.is_repeat(subs, i))
    }

    /// Whether the members of a concatenation hold a zero-width
    /// sub-expression that [`ConcatMembers`] drops: one equal to an earlier
    /// member of its run.  Like the branches of an alternation, the members
    /// of a run are compared one by one up to [`MAX_PAIRWISE_BRANCHES`] of
    /// them, and through `branches` past that.
    fn has_zero_width_repeat(&mut self, subs: &[Hir]) -> bool {
        let mut start = 0;
        for end in 0..=subs.len() {
            if end < subs.len() && is_zero_width(&subs[end]) {
                continue;
            }
            if end - start > 1 && self.has_duplicate_branch(&subs[start..end]) {
                return true;
            }
            start = end + 1;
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
        let hash = hash_branch(&self.hasher, &subs[i]);
        #[cfg(test)]
        {
            self.branches_hashed += 1;
        }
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

/// How many of `earlier` are compared with `hir`, one after the other until
/// one equals it, and whether one does.
fn compare_each(earlier: &[Hir], hir: &Hir) -> (usize, bool) {
    match earlier.iter().position(|e| e == hir) {
        Some(i) => (i + 1, true),
        None => (earlier.len(), false),
    }
}

/// The [`structural_hash`] of `hir`, seeded by `hasher`.
fn hash_branch(hasher: &ahash::RandomState, hir: &Hir) -> u64 {
    let mut state = hasher.build_hasher();
    structural_hash(hir, &mut state);
    state.finish()
}

/// Alternations of at most this many branches are deduplicated by
/// comparing each branch with the earlier ones, without hashing: two
/// different branches usually differ at their first node, where hashing
/// goes through every branch whole, at every level of nested alternations
/// (`x(?:x(?:…)|q)|q`).  At most 120 comparisons; past that, a hash table
/// keeps the time linear in the number of branches.  A chain of
/// alternations ([`HirOptimizer::chain`]) is compared the same way until
/// it holds more than this many branches, or one of its alternations has
/// more.  Wider alternations nested
/// through concatenations still hash their branches whole at every level:
/// time O(size × depth), the depth bounded by the parser's nesting limit.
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
    if !collapses(outer_min, outer_max, &sub) {
        // No collapse possible — just wrap.
        return Hir::repetition(Repetition {
            min: outer_min,
            max: outer_max,
            greedy,
            sub: Box::new(sub),
        });
    }
    let HirKind::Repetition(inner_rep) = sub.into_kind() else {
        unreachable!("`collapses` checked that it is a repetition");
    };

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

    // The innermost sub, moved with its box.
    Hir::repetition(Repetition {
        min: combined_min,
        max: combined_max,
        greedy,
        sub: inner_rep.sub,
    })
}

/// Whether the quantifier `(outer_min, outer_max)` on `sub` collapses
/// with it ([`collapse_repetition`]): both are `?`, `*` or `+`.
fn collapses(outer_min: u32, outer_max: Option<u32>, sub: &Hir) -> bool {
    is_simple_quantifier(outer_min, outer_max)
        && matches!(sub.kind(), HirKind::Repetition(inner)
            if is_simple_quantifier(inner.min, inner.max))
}

impl HirOptimizer {
    /// `sub{min,max}` built with [`collapse_repetition`], after taking the
    /// zero-width laps out of an unbounded loop (transformation 6).
    ///
    /// Applies when `max` is unbounded, `sub` has a zero-width path, and every
    /// branch of `sub` (its alternatives, or `sub` itself) is zero-width (goes
    /// to `Z`), consuming on every path (goes to `P`, as `X` if it is
    /// `X{1,k}`), `X{0,k}` of a consuming `X` (`X` goes to `P`, the empty
    /// string to `Z`), a guarded lap, zero-width parts and one `X{0,k}` of a
    /// consuming `X`, where `Z` is not used (the concatenation with `X{1,k}`
    /// goes to `P`), or a sequence of parts that all match the empty string
    /// everywhere, which stands for its parts, each of them one of these.
    /// Then, with `Z` and `P` the alternations of their branches:
    ///
    /// - `S*` is `P*`, and so is `S{n,}` for every `n` when `Z` matches the
    ///   empty string everywhere;
    /// - `S+` is `P+|Z`;
    /// - `S{n,}`, `n >= 2`, is left as written: it needs copies of `P`.
    ///
    /// Exact: a lap that consumes nothing adds no byte, and testing a position
    /// again tests nothing new, so a run of the loop is its consuming laps plus
    /// at most one test, needed only below the minimum
    /// (`plans/zero-width-repeats.md`, sections 3 and 4).  The loop of the
    /// result has no zero-width path, so the NFA gets no zero-width cycle from
    /// it.  Nothing is copied, no count grows, and the estimate does not grow.
    /// Bounded repetitions are left alone: the builder may unroll them, and a
    /// rewrite there can cost an unroll (section 3.9).
    ///
    /// A lap `X{0,k}` or `X{1,k}` of a consuming `X` is `X` in a loop:
    /// `(…|X{1,k}|…)*` is `(…|X|…)*`, and `+` the same, since a run of
    /// `X{1,k}` laps is a run of `X` laps and an `X` lap is an `X{1,k}` one.
    /// `X` costs less than `X{0,k}`, and no more than `X{1,k}`.
    ///
    /// A guarded lap `G1…X{0,k}…Gj`, with zero-width `Gi`, splits as the
    /// plan's `p` and `z` of a concatenation (section 3.1): no part in front
    /// of `X{0,k}` has a `p`, so `p` is the one term `G1…X{1,k}…Gj`, and `z`
    /// is `G1…Gj`.  Where `Z` is used (`S+`, `Z` holding only where an
    /// assertion does), `z` would be a copy of the zero-width parts, which
    /// can make the estimate grow, so the loop is left as written.  Where
    /// it is not, the branch goes to `P` once, and `X{1,k}` costs no more
    /// than `X{0,k}`.
    ///
    /// A sequence `R1…Rk` whose parts all match the empty string everywhere
    /// stands for `R1|…|Rk` in an unbounded loop (plan, section 5.1): each
    /// `Ri` is part of the sequence, whose other parts can match empty, and
    /// the sequence is part of `(R1|…|Rk){k}`, so the loops over either body
    /// match the same.  The body then matches the empty string everywhere,
    /// so `Z` is not used and `S{n,}` is `P*`.  It is not so with a bound
    /// (`(?:a?b?){0,2}` matches `aab`, `(?:a|b){0,2}` does not) or with a
    /// part that matches empty only where an assertion holds (`(?:a?\b)*`
    /// is not `(?:a|\b)*`).  The alternation adds `k - 1` splits, and each
    /// part saves at least one state: it matches the empty string
    /// everywhere, so it is, or has a branch that is, `X{0,k}`, which goes
    /// to `P` as `X`, a zero-width branch, which `Z` not being used drops,
    /// or a sequence again, which saves one more than it adds.  So the
    /// estimate does not grow: `(?:(?:ab)*(?:cd)*)*` is `(?:ab|cd)*`.
    ///
    /// The rule is also tried on the loop that collapsing two quantifiers
    /// makes: `(?:S?)*` is `S*`, which the rule takes when `S` has a zero-width
    /// lap, though `S?` is not a body it takes.  The body was optimized first,
    /// so the loop that collapses holds no other quantifier to collapse.
    fn without_zero_width_laps(
        &mut self,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        sub: Hir,
    ) -> Hir {
        if let Some(z_everywhere) = zero_width_laps(min, max, &sub) {
            return self.take_zero_width_laps_out(min, greedy, sub, z_everywhere);
        }
        let collapsed = collapse_repetition(min, max, greedy, sub);
        let laps = match collapsed.kind() {
            HirKind::Repetition(rep) => zero_width_laps(rep.min, rep.max, &rep.sub),
            _ => None,
        };
        let Some(z_everywhere) = laps else {
            return collapsed;
        };
        let HirKind::Repetition(rep) = collapsed.into_kind() else {
            unreachable!("checked above");
        };
        self.take_zero_width_laps_out(rep.min, rep.greedy, *rep.sub, z_everywhere)
    }

    /// The loop `sub{min,}` without its zero-width laps, once
    /// [`zero_width_laps`] has found that the rule applies and whether `Z`
    /// matches the empty string everywhere.
    fn take_zero_width_laps_out(
        &mut self,
        min: u32,
        greedy: bool,
        sub: Hir,
        z_everywhere: bool,
    ) -> Hir {
        let mut laps = Laps::default();
        for branch in into_branches(sub) {
            laps.add(branch, &self.hasher);
        }
        let Laps {
            mut consuming,
            mut zero_width,
            may_repeat,
        } = laps;
        // The branches of `sub` are distinct, but `X` of a lap `X{0,k}` or
        // `X{1,k}`, or a branch of it, a guarded lap with `X{1,k}` and the
        // parts of a sequence can equal another branch of `P`:
        // `(?:ab|(?:ab)?)*` is `(?:ab)*`, `(?:ab|(?:ab|cd)?)*` is `(?:ab|cd)*`,
        // `(?:a{1,2}|a{0,2}|\b)+` is `a*`, `(?:a?\b|a\b)*` is `(?:a\b)*`,
        // `(?:a?a?)*` is `a*`.
        if may_repeat {
            consuming = self.without_repeats(consuming);
        }
        let p = (!consuming.is_empty()).then(|| Hir::alternation(consuming));
        if min == 0 || z_everywhere {
            return p.map_or_else(Hir::empty, |p| collapse_repetition(0, None, greedy, p));
        }
        // `S+` with a `Z` that holds only where an assertion does.  The body
        // has a zero-width path and no optional or guarded lap or sequence,
        // so `Z` is not empty.  The branches of `Z` are distinct branches of `sub`, and none
        // equals `P+`, which consumes: the alternation has no repeat.
        debug_assert!(!zero_width.is_empty(), "no zero-width branch");
        match p {
            Some(p) => {
                zero_width.insert(0, collapse_repetition(1, None, greedy, p));
                Hir::alternation(zero_width)
            }
            None => Hir::alternation(zero_width),
        }
    }

    /// `subs` without the branches equal to an earlier one, compared one by one
    /// up to [`MAX_PAIRWISE_BRANCHES`] of them and looked up in `branches`
    /// past that, so that the time is linear in their number.  The analysis
    /// is done with `branches` by the time the rewrite runs, and nothing else
    /// uses it until this returns.
    fn without_repeats(&mut self, subs: Vec<Hir>) -> Vec<Hir> {
        if subs.len() <= MAX_PAIRWISE_BRANCHES {
            let mut kept: Vec<Hir> = Vec::with_capacity(subs.len());
            for sub in subs {
                let (_compared, found) = compare_each(&kept, &sub);
                #[cfg(test)]
                {
                    self.branch_comparisons += _compared;
                }
                if !found {
                    kept.push(sub);
                }
            }
            return kept;
        }
        self.clear_branches(subs.len());
        let repeats: Vec<bool> = (0..subs.len()).map(|i| self.is_repeat(&subs, i)).collect();
        subs.into_iter()
            .zip(repeats)
            .filter_map(|(sub, repeat)| (!repeat).then_some(sub))
            .collect()
    }
}

/// Whether [`HirOptimizer::without_zero_width_laps`] takes the zero-width
/// laps out of `sub{min,max}`, and if so whether `Z` matches the empty
/// string everywhere.  Looks at `sub` by reference, so that the analysis
/// can tell without building anything and the rewrite leaves `sub` whole
/// when the rule does not apply.
fn zero_width_laps(min: u32, max: Option<u32>, sub: &Hir) -> Option<bool> {
    if max.is_some() || !has_zero_width_path(sub) {
        return None;
    }
    let mut z_everywhere = false;
    let mut guarded = false;
    for branch in branches(sub) {
        z_everywhere |= laps_of(branch, z_everywhere, &mut guarded)?;
    }
    // Unless `Z` holds everywhere, `S+` uses it, and `S{n,}`, `n >= 2`,
    // would need copies of `P`; a guarded lap is only split where `Z` is
    // not used.
    let largest_min = if guarded { 0 } else { 1 };
    (min <= largest_min || z_everywhere).then_some(z_everywhere)
}

/// Whether every lap `branch` stands for is one the rule takes, and if so
/// whether one of them makes `Z` match the empty string everywhere.
/// `known` tells that another branch already does, so that
/// [`matches_empty_everywhere`] need not walk this one; `guarded` is set
/// when a guarded lap is met.
fn laps_of(branch: &Hir, known: bool, guarded: &mut bool) -> Option<bool> {
    Some(match Lap::of(branch)? {
        Lap::ZeroWidth => !known && matches_empty_everywhere(branch),
        Lap::Consuming => false,
        Lap::Optional => true,
        Lap::Guarded(_) => {
            *guarded = true;
            false
        }
        Lap::Sequence => {
            let HirKind::Concat(parts) = branch.kind() else {
                unreachable!("a sequence is a concatenation");
            };
            for part in parts {
                for lap in branches(part) {
                    laps_of(lap, true, guarded)?;
                }
            }
            true
        }
    })
}

/// The branches of `P` and `Z` of a loop body, as
/// [`HirOptimizer::take_zero_width_laps_out`] splits them.
#[derive(Default)]
struct Laps {
    consuming: Vec<Hir>,
    zero_width: Vec<Hir>,
    /// Whether a branch of `P` may equal another: a lap `X{0,k}` or
    /// `X{1,k}`, a guarded lap or a sequence was split.
    may_repeat: bool,
}

impl Laps {
    /// Add the laps of `branch`, which [`laps_of`] has accepted.  `hasher`
    /// joins the zero-width parts of a guarded lap ([`ConcatMembers`]).
    fn add(&mut self, branch: Hir, hasher: &ahash::RandomState) {
        match Lap::of(&branch) {
            Some(Lap::ZeroWidth) => self.zero_width.push(branch),
            // `X{1,k}` is `X`, which an alternation joins branch by branch.
            Some(Lap::Consuming) => match branch.kind() {
                HirKind::Repetition(rep) if rep.min == 1 => {
                    let HirKind::Repetition(rep) = branch.into_kind() else {
                        unreachable!("checked above");
                    };
                    self.consuming.extend(into_branches(*rep.sub));
                    self.may_repeat = true;
                }
                _ => self.consuming.push(branch),
            },
            // `X{0,k}` is `X` too; its empty string makes `Z` hold
            // everywhere: `Z` is not used.
            Some(Lap::Optional) => {
                let HirKind::Repetition(rep) = branch.into_kind() else {
                    unreachable!("an optional lap is a repetition");
                };
                self.consuming.extend(into_branches(*rep.sub));
                self.may_repeat = true;
            }
            // `Z` is not used ([`zero_width_laps`]): the concatenation with
            // `X{1,k}` goes to `P`, its zero-width parts joined again into
            // one run (`\b(?:\ba)?` gives `\ba`).
            Some(Lap::Guarded(i)) => {
                let HirKind::Concat(parts) = branch.into_kind() else {
                    unreachable!("a guarded lap is a concatenation");
                };
                let mut p = ConcatMembers::with_capacity(parts.len());
                for (j, part) in parts.into_iter().enumerate() {
                    let part = if j == i {
                        let HirKind::Repetition(rep) = part.into_kind() else {
                            unreachable!("the guarded part is a repetition");
                        };
                        collapse_repetition(1, rep.max, rep.greedy, *rep.sub)
                    } else {
                        part
                    };
                    p.push(part, hasher);
                }
                self.consuming.push(p.finish());
                self.may_repeat = true;
            }
            // Its parts become branches of the loop, those of an alternation
            // one by one.  It matches the empty string everywhere, so `Z` is
            // not used.
            Some(Lap::Sequence) => {
                let HirKind::Concat(parts) = branch.into_kind() else {
                    unreachable!("a sequence is a concatenation");
                };
                for part in parts {
                    for lap in into_branches(part) {
                        self.add(lap, hasher);
                    }
                }
                self.may_repeat = true;
            }
            None => unreachable!("laps_of accepted every lap"),
        }
    }
}

/// What one branch of a loop body is to
/// [`HirOptimizer::without_zero_width_laps`].
enum Lap {
    /// Only matches the empty string: goes to `Z`.
    ZeroWidth,
    /// Consumes on every path: goes to `P`.
    Consuming,
    /// `X{0,k}` of a consuming `X`: `X` goes to `P`, the empty string to
    /// `Z`.
    Optional,
    /// A concatenation of zero-width parts and one `X{0,k}` of a consuming
    /// `X`, the part at this index, such as `a?\b`: the concatenation with
    /// `X{1,k}` goes to `P`, the zero-width parts to `Z`, so it is only
    /// split where `Z` is not used.
    Guarded(usize),
    /// A concatenation whose parts all match the empty string everywhere,
    /// such as `a?b?`: in an unbounded loop, its parts become branches of
    /// the body, `(?:a?b?)*` is `(?:a?|b?)*`.
    Sequence,
}

impl Lap {
    /// The kind of `branch`, or `None` when it can match empty in another
    /// way (`a?\ba?`, `(?:a?b?){2}`).  The parts of a sequence are not
    /// looked at ([`laps_of`]).
    fn of(branch: &Hir) -> Option<Lap> {
        if is_zero_width(branch) {
            Some(Lap::ZeroWidth)
        } else if !has_zero_width_path(branch) {
            Some(Lap::Consuming)
        } else if let HirKind::Repetition(rep) = branch.kind()
            && rep.min == 0
            && !has_zero_width_path(&rep.sub)
        {
            Some(Lap::Optional)
        } else if let HirKind::Concat(parts) = branch.kind() {
            if parts.iter().all(matches_empty_everywhere) {
                Some(Lap::Sequence)
            } else {
                guarded_part(parts).map(Lap::Guarded)
            }
        } else {
            None
        }
    }
}

/// The index of the one part of a concatenation that is not zero-width,
/// when it is `X{0,k}` of a consuming `X`: an optional lap guarded by
/// assertions ([`Lap::Guarded`]).
fn guarded_part(parts: &[Hir]) -> Option<usize> {
    let mut wide = parts
        .iter()
        .enumerate()
        .filter(|(_, part)| !is_zero_width(part));
    let (i, part) = wide.next()?;
    if wide.next().is_some() {
        return None;
    }
    let HirKind::Repetition(rep) = part.kind() else {
        return None;
    };
    (rep.min == 0 && !has_zero_width_path(&rep.sub)).then_some(i)
}

/// The alternatives of `hir` if it is an alternation, else `hir` itself.
fn branches(hir: &Hir) -> &[Hir] {
    match hir.kind() {
        HirKind::Alternation(subs) => subs,
        _ => std::slice::from_ref(hir),
    }
}

/// [`branches`], taken out of `hir`.
fn into_branches(hir: Hir) -> Vec<Hir> {
    if !matches!(hir.kind(), HirKind::Alternation(_)) {
        return vec![hir];
    }
    let HirKind::Alternation(subs) = hir.into_kind() else {
        unreachable!("checked above");
    };
    subs
}

/// Whether some path through `hir` consumes nothing, assertions taken as
/// passable: the NFA can cross it on epsilon edges only.
///
/// `regex-syntax` caches a syntactic minimum length on every node, with
/// assertions of length 0.  It is `None` when a never-matching class lies
/// below, through every kind of node, even where the class can be skipped
/// (`[a&&b]*`, `[a&&b]|\b`).  Where it is `Some`, every node below has a
/// length too, and the length is 0 exactly when such a path exists: a sum
/// of lengths is 0 when every part is, a minimum when some branch is, and
/// `X{n,m}` has `n` times the length of `X`.  So the walk only descends
/// below a never-matching class, and costs O(1) elsewhere.
/// `tests::test_has_zero_width_path_matches_the_walk` checks both against
/// the plain walk.
fn has_zero_width_path(hir: &Hir) -> bool {
    match hir.properties().minimum_len() {
        Some(len) => len == 0,
        None => match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => true,
            HirKind::Literal(lit) => lit.0.is_empty(),
            HirKind::Class(_) => false,
            HirKind::Capture(cap) => has_zero_width_path(&cap.sub),
            HirKind::Concat(subs) => subs.iter().all(has_zero_width_path),
            HirKind::Alternation(subs) => subs.iter().any(has_zero_width_path),
            HirKind::Repetition(rep) => rep.min == 0 || has_zero_width_path(&rep.sub),
        },
    }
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

/// What [`is_zero_width_no_op`] needs to know of the branches of an
/// alternation met so far: whether all are zero-width and, while they are,
/// whether one matches the empty string everywhere.  The same with the
/// branches written in nested alternations or once these are built, and
/// with or without the duplicates.
#[derive(Clone, Copy)]
struct Level {
    zero_width: bool,
    empty_everywhere: bool,
}

impl Level {
    /// No branch yet.
    const NONE: Level = Level {
        zero_width: true,
        empty_everywhere: false,
    };

    /// The level with `branch` too.
    fn with(self, branch: &Hir) -> Level {
        let zero_width = self.zero_width && is_zero_width(branch);
        Level {
            zero_width,
            empty_everywhere: zero_width
                && (self.empty_everywhere || matches_empty_everywhere(branch)),
        }
    }

    /// The level with the branches of `inner` too.
    fn join(self, inner: Level) -> Level {
        let zero_width = self.zero_width && inner.zero_width;
        Level {
            zero_width,
            empty_everywhere: zero_width && (self.empty_everywhere || inner.empty_everywhere),
        }
    }

    /// Whether an alternation of these branches is a zero-width no-op.
    fn is_no_op(self) -> bool {
        self.zero_width && self.empty_everywhere
    }
}

/// `hir`, or the empty expression when `hir` is a zero-width no-op.
fn drop_zero_width_no_op(hir: Hir) -> Hir {
    if is_zero_width_no_op(&hir) {
        Hir::empty()
    } else {
        hir
    }
}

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
///
/// A new member is compared with each member of its run up to
/// [`MAX_PAIRWISE_BRANCHES`] of them, then looked up in `run_table`, so
/// that a long run costs time linear in its length.  The table is the
/// concatenation's own: the members are optimized, and the concatenations
/// among them deduplicated, between two of its pushes.
struct ConcatMembers {
    members: Vec<Hir>,
    /// Index in `members` of the first member of the current run.
    run_start: usize,
    /// The members of the current run, as `(hash, index in members)`, once
    /// it holds more than [`MAX_PAIRWISE_BRANCHES`]; empty before.
    run_table: HashTable<(u64, usize)>,
    /// Comparisons of two members made to find the repeats.
    #[cfg(test)]
    comparisons: usize,
}

impl ConcatMembers {
    fn with_capacity(capacity: usize) -> Self {
        ConcatMembers {
            members: Vec::with_capacity(capacity),
            run_start: 0,
            run_table: HashTable::new(),
            #[cfg(test)]
            comparisons: 0,
        }
    }

    /// Add `sub`, or its members if it is a concatenation.  `regex-syntax`
    /// builds no concatenation that holds one, so one level is enough.
    fn push(&mut self, sub: Hir, hasher: &ahash::RandomState) {
        if !matches!(sub.kind(), HirKind::Concat(_)) {
            self.push_member(sub, hasher);
            return;
        }
        let HirKind::Concat(members) = sub.into_kind() else {
            unreachable!("checked above");
        };
        for member in members {
            self.push_member(member, hasher);
        }
    }

    /// Add `sub`, unless it is empty or repeats a member of its run.
    fn push_member(&mut self, sub: Hir, hasher: &ahash::RandomState) {
        if matches!(sub.kind(), HirKind::Empty) {
            return;
        }
        if !is_zero_width(&sub) {
            self.members.push(sub);
            self.run_start = self.members.len();
            self.end_run();
            return;
        }
        let run_len = self.members.len() - self.run_start;
        if run_len < MAX_PAIRWISE_BRANCHES {
            let (_compared, found) = compare_each(&self.members[self.run_start..], &sub);
            #[cfg(test)]
            {
                self.comparisons += _compared;
            }
            if !found {
                self.members.push(sub);
            }
            return;
        }
        if self.run_table.is_empty() {
            self.run_table.reserve(run_len + 1, |&(h, _)| h);
            for index in self.run_start..self.members.len() {
                let hash = hash_branch(hasher, &self.members[index]);
                self.run_table
                    .insert_unique(hash, (hash, index), |&(h, _)| h);
            }
        }
        let hash = hash_branch(hasher, &sub);
        let members = &self.members;
        #[cfg(test)]
        let comparisons = &mut self.comparisons;
        let same = |&(h, j): &(u64, usize)| {
            #[cfg(test)]
            if h == hash {
                *comparisons += 1;
            }
            h == hash && members[j] == sub
        };
        if self.run_table.find(hash, same).is_some() {
            return;
        }
        let index = self.members.len();
        self.run_table
            .insert_unique(hash, (hash, index), |&(h, _)| h);
        self.members.push(sub);
    }

    /// Empty `run_table` at the end of a run.  `clear` takes time in the
    /// capacity of the table, so one that a much longer run grew is
    /// replaced instead: a short run does not pay for the longest one.
    fn end_run(&mut self) {
        if self.run_table.capacity() > 4 * self.run_table.len() {
            self.run_table = HashTable::new();
        } else {
            self.run_table.clear();
        }
    }

    /// The concatenation of the members kept.
    fn finish(self) -> Hir {
        Hir::concat(self.members)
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
    /// whose branches join those of the outer one before the repeats are
    /// found: the branches of both are compared.
    #[test]
    fn test_dedup_alternation_across_captures() {
        assert_opt("ab|(ab|cd)", "ab|cd");
        assert_opt("(ab|cd)|ab", "ab|cd");
        assert_opt("(ab|cd)|(cd|ef)", "ab|cd|ef");
        assert_opt("x(?:ab|(cd|ab))", "x(?:ab|cd)");
        // A nested alternation that is a zero-width no-op is one empty
        // branch, as if it were built, even when its own empty branch
        // repeats an earlier one.
        assert_opt(r"x|(\b|)", "x|");
        assert_opt(r"|x|(\b|)", "|x");
        assert_opt(r"x|(\B|(\b|))", "x|");
        assert_opt(r"x|(\b|a*)", r"x|\b|a*");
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
        let subs: Vec<Hir> = (0..DISTINCT).chain(0..DISTINCT).map(branch).collect();
        let mut optimizer = HirOptimizer::new();
        let optimized = optimizer.optimize(Hir::alternation(subs));
        let comparisons = optimizer.branch_comparisons;
        assert_eq!(
            optimized,
            Hir::alternation((0..DISTINCT).map(branch).collect())
        );
        assert!(
            (DISTINCT..2 * DISTINCT).contains(&comparisons),
            "{comparisons} comparisons"
        );
    }

    /// Up to [`MAX_PAIRWISE_BRANCHES`] branches, each branch is compared
    /// with every earlier one, and none is hashed; one more, and they are
    /// hashed, and only the repeat is compared, with its first occurrence:
    /// in the analysis and in the chain of the rewrite alike.  The repeat
    /// is dropped either way.
    #[test]
    fn test_dedup_pairwise_up_to_the_threshold() {
        let branch = |i: usize| Hir::literal(format!("b{i:02}").into_bytes());
        for n in [MAX_PAIRWISE_BRANCHES, MAX_PAIRWISE_BRANCHES + 1] {
            // `n - 1` distinct branches, then the first one again.
            let subs: Vec<Hir> = (0..n - 1).chain([0]).map(branch).collect();
            let pairwise = n <= MAX_PAIRWISE_BRANCHES;
            let mut optimizer = HirOptimizer::new();
            let optimized = optimizer.optimize(Hir::alternation(subs));
            assert_eq!(
                optimized,
                Hir::alternation((0..n - 1).map(branch).collect()),
                "{n}"
            );
            let comparisons = if pairwise {
                (n - 2) * (n - 1) / 2 + 1
            } else {
                1
            };
            let hashed = if pairwise { 0 } else { n };
            assert_eq!(
                optimizer.branch_comparisons,
                2 * comparisons,
                "{n} branches"
            );
            assert_eq!(optimizer.branches_hashed, 2 * hashed, "{n} branches");
        }
    }

    /// A hashed chain inside a hashed one, through a concatenation, finds
    /// the repeats among its own branches only; a no-op level inside a
    /// hashed chain takes its branches out of the table; closing a chain
    /// leaves the branches of the one around it, and its mode (hashed or
    /// compared one by one).  The equal branches of the two chains hash
    /// apart, so that a lookup does not go through those of the other
    /// chain.
    #[test]
    fn test_nested_hashed_chains() {
        let set = |prefix: &str, n: usize| -> String {
            let branches: Vec<String> = (0..n).map(|i| format!("{prefix}{i:02}")).collect();
            branches.join("|")
        };
        let (b, c) = (set("b", 17), set("c", 17));
        assert_opt(
            &format!("{b}|x(?:{c}|b00|c00)"),
            &format!("{b}|x(?:{c}|b00)"),
        );
        assert_opt(&format!(r"{b}|(\b|^|)|^|\b"), &format!(r"{b}||^|\b"));
        assert_opt(
            &format!("{b}|x(?:{c}|c00)|b03|y"),
            &format!("{b}|x(?:{c})|y"),
        );
        // A hashed chain inside one still compared one by one.
        assert_opt(&format!("a|x(?:{c}|c00)|a"), &format!("a|x(?:{c})"));

        let comparisons = |inner: &str| {
            let mut optimizer = HirOptimizer::new();
            optimizer.optimize(raw(&format!("{}|w(?:{inner}|(x))|y", set("b", 32))));
            optimizer.branch_comparisons
        };
        assert_eq!(comparisons(&set("b", 32)), comparisons(&set("d", 32)));
    }

    /// Alternations nested through capture groups make one chain: each
    /// branch is hashed once, not once per level.  Alternations nested
    /// through concatenations make a chain each, here of two branches,
    /// compared without hashing the subtrees below.
    #[test]
    fn test_nested_alternations_hash_each_branch_once() {
        const DISTINCT: usize = 1_000;
        const LEVELS: usize = 100;
        let distinct: Vec<String> = (0..DISTINCT).map(|i| format!("x{i:04}y")).collect();
        let distinct = distinct.join("|");
        // Every branch twice, so that the alternation is rewritten.
        let mut pattern = format!("({distinct}|{distinct})");
        let mut expected = distinct;
        for k in 0..LEVELS {
            pattern = format!("({pattern})|q{k:03}z");
            expected = format!("{expected}|q{k:03}z");
        }
        let mut optimizer = HirOptimizer::new();
        assert_eq!(optimizer.optimize(raw(&pattern)), raw(&expected));
        let hashed = optimizer.branches_hashed;
        assert!(
            hashed <= 2 * (2 * DISTINCT + LEVELS),
            "{hashed} branches hashed"
        );

        let mut pattern = String::from("(ab|ab)");
        let mut expected = String::from("ab");
        for k in 0..50 {
            pattern = format!("x(?:{pattern})|q{k:02}z");
            expected = format!("x(?:{expected})|q{k:02}z");
        }
        let mut optimizer = HirOptimizer::new();
        assert_eq!(optimizer.optimize(raw(&pattern)), raw(&expected));
        assert_eq!(optimizer.branches_hashed, 0);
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
    const RULE_PATTERNS: [&str; 31] = [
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
        // Loops whose zero-width laps come out, with no capture group to
        // make them non-optimal, and loops that keep them.
        r"(?:\b|a)*x",
        r"(?:\B|a|b)+x",
        "(?:a{0,2})+",
        r"(?:\b|a?){3,}",
        r"x(?:(?:\b|a)+b|$)*",
        r"(?:\b|a){2,}x",
        r"(?:a?\b)*x",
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
            r"(?:\b|a){2,}x",
            r"(?:\b|a)x",
            r"(?:\b^)x",
            r"(?:\b|$)x",
            r"(?:a?\b)x",
            r"(?:\ba?)?x",
            r"a*\bx",
        ] {
            assert_opt(pattern, pattern);
        }
    }

    // ── Zero-width laps ──

    /// Unbounded loops whose zero-width laps come out (transformation 6).
    #[test]
    fn test_take_zero_width_laps_out() {
        for (input, expected) in [
            (r"(?:\b|a)*x", "a*x"),
            (r"(?:$|a|b)*", "(?:a|b)*"),
            (r"(?:\B|a)+", r"(?:a+|\B)"),
            (r"(?:\b|(?m:^)|ab)+x", r"(?:(?:ab)+|\b|(?m:^))x"),
            (r"(?:\b|a{0,2}|b)+", "(?:a|b)*"),
            (r"(?:\B|(?:ab)*)+", "(?:ab)*"),
            (r"(?:\b|a|b?){3,}", "(?:a|b)*"),
            ("(?:a{0,2})+", "a*"),
            ("(?:a{0,2}){5,}", "a*"),
            // `Z` holds everywhere through the empty string of `a{0,2}`.
            (r"(?:\b|a{0,2}){3,}x", "a*x"),
            ("(?:a?){2,}", "a*"),
            ("(?:e|){2,}", "e*"),
            ("(?:e*|y){40,}", "(?:e|y)*"),
            // `X{1,k}` is `X` in the loop too.
            (r"(?:\b|a{1,5})*", "a*"),
            (r"(?:\b|a{0,500})*x", "a*x"),
            (r"(?:\B|(?:ab)+|c)+x", r"(?:(?:ab|c)+|\B)x"),
            (r"(?:\B|(?:ab){1,3}|(?:ab)?)+x", "(?:ab)*x"),
            // A lazy loop stays lazy.
            (r"(?:\b|a)*?x", "a*?x"),
            // The body's own loops first, then the loop: `(?:\b|a)*` is
            // `a*`, the branch `a*` goes to `P` as `a+`.
            (r"(?:(?:\b|a)*|\B)+x", "a*x"),
            (r"(?:(?:\b|a)+b|$)*x", r"(?:(?:a+|\b)b)*x"),
            // The loop that collapsing two quantifiers makes: `(?:S?)*` is
            // `S*`.
            (r"(?:(?:\b|a)?)*x", "a*x"),
            (r"((a|\b)?)+x", "a*x"),
            ("(?:(?:ab|)?)+", "(?:ab)*"),
            (r"(?:(?:\B|a)?)+?x", "a*?x"),
            // `X{1,k}` of an optional lap equal to another branch of `P`.
            ("(?:ab|(?:ab)?)*", "(?:ab)*"),
            (r"(?:a{1,2}|a{0,2}|\b)+", "a*"),
            (r"(?:(?:|b)+|(?:\B|b)+)+", "b*"),
            ("(?:ab|(?:ab|cd)?)*", "(?:ab|cd)*"),
            // A guarded lap where `Z` is not used: `…X{1,k}…` goes to `P`,
            // its zero-width parts one run without repeats.
            (r"(?:a?\b)*x", r"(?:a\b)*x"),
            (r"(?:\ba?)*x", r"(?:\ba)*x"),
            (r"(?:\b(?:ab)*$)*", r"(?:\b(?:ab)+$)*"),
            (r"(?:a?\b|a\b)*x", r"(?:a\b)*x"),
            (r"(?:a?\b)*?x", r"(?:a\b)*?x"),
            (r"(?:a?\b|b?)+x", r"(?:a\b|b)*x"),
            (r"(?:a{0,2}\b|b?){2,}x", r"(?:a{1,2}\b|b)*x"),
            (r"(?:\b(?:\ba)?)*x", r"(?:\ba)*x"),
            (r"(?:(?:a\b)?\b)*x", r"(?:a\b)*x"),
            // A sequence of parts that all match the empty string
            // everywhere stands for its parts.
            ("(?:a?b?)*", "(?:a|b)*"),
            ("(?:a?b?)+", "(?:a|b)*"),
            ("(?:a?b?){3,}", "(?:a|b)*"),
            ("(?:a?b?)*?", "(?:a|b)*?"),
            ("(?:x|a?b?)+", "(?:x|a|b)*"),
            ("(?:(?:ab)*(?:cd)*)*", "(?:ab|cd)*"),
            ("(?:(?:ab)?(?:cd)?)*x", "(?:ab|cd)*x"),
            ("(?:(?:(?:ab)*|cd)(?:ef)*)*", "(?:ab|cd|ef)*"),
            ("(?:a?a?)*", "a*"),
            ("(?:(?:ab|)(?:ab|))*", "(?:ab)*"),
            (r"(?:(?:\b|a?)b?)*", "(?:a|b)*"),
            (r"(?:a?(?:\b|b?))+x", "(?:a|b)*x"),
            // The inner loop first, then the outer one.
            ("(?:(?:a?b?)*c?)*", "(?:(?:a|b)|c)*"),
            // A guarded lap in a sequence, where `Z` is not used.
            (r"(?:(?:a?\b|)b?)*x", r"(?:a\b|b)*x"),
            (r"(?:(?:a?\b|)b?)+x", r"(?:a\b|b)*x"),
        ] {
            assert_opt(input, expected);
            // The analysis finds every one of them changed.
            assert!(
                !HirOptimizer::new().analyze(&raw(input)),
                "`{input}`: analysis"
            );
        }
    }

    /// `P` with more than [`MAX_PAIRWISE_BRANCHES`] branches is
    /// deduplicated through `branches`: each `X{1,k}` of an optional lap is
    /// found equal to its branch of `P` without comparing every pair.
    #[test]
    fn test_take_zero_width_laps_out_of_a_wide_body() {
        let branches: Vec<String> = (0..20).map(|i| format!("b{i:02}")).collect();
        let optional: Vec<String> = branches.iter().map(|b| format!("(?:{b})?")).collect();
        let input = format!("(?:{}|{})*", branches.join("|"), optional.join("|"));
        let expected = format!("(?:{})*", branches.join("|"));
        let mut optimizer = HirOptimizer::new();
        assert_eq!(optimizer.optimize(raw(&input)), raw(&expected), "`{input}`");
        // Each of the 20 repeats compared with its first occurrence, and
        // hash collisions; every pair would be 780.
        let comparisons = optimizer.branch_comparisons;
        assert!((20..40).contains(&comparisons), "{comparisons} comparisons");
    }

    /// The results of the rule without consuming branches, which no parsed
    /// pattern reaches: `regex-syntax` gives a zero-width body at most one
    /// lap, so its loop is bounded.
    #[test]
    fn test_take_zero_width_laps_out_of_a_zero_width_body() {
        let mut optimizer = HirOptimizer::new();
        let body = || raw(r"\b|$");
        assert_eq!(
            optimizer.without_zero_width_laps(0, None, true, body()),
            Hir::empty()
        );
        assert_eq!(
            optimizer.without_zero_width_laps(1, None, true, body()),
            body()
        );
        // `Z` holds everywhere: the loop is the empty expression.
        assert_eq!(
            optimizer.without_zero_width_laps(3, None, true, raw(r"\b|")),
            Hir::empty()
        );
    }

    /// The loops that keep their zero-width laps: bounded, `{n,}` with
    /// `n >= 2` and an assertion in `Z`, and branches that can match
    /// empty in another way.
    #[test]
    fn test_keep_loops_with_other_zero_width_laps() {
        for pattern in [
            r"(?:\b|a)?x",
            r"(?:\b|a){0,5}x",
            r"(?:\b|a){1,5}x",
            "(?:a?){3,5}x",
            r"(?:\b|a){2,}x",
            r"(?:\b|$|a{1,2}){3,}x",
            r"(?:(?:\b|a){0,3}|b)*x",
            // A guarded lap where `Z` is used: its zero-width parts would be
            // copied into `Z`.
            r"(?:a{0,2}\b|b)+x",
            r"(?:a?\b)+x",
            r"(?:\ba?\b)+x",
            r"(?:a?\b|\b)+x",
            r"(?:a?\b){2,}x",
            // Two parts that can consume, one of them not `X{0,k}`.
            r"(?:a?\ba?)*x",
            r"(?:\b(?:a?){1,2})*x",
            // A sequence under a bound, or with a part that matches empty
            // only where an assertion holds, or with a part that is not a
            // lap.
            "(?:a?b?){0,2}x",
            "(?:a?b?){2,4}x",
            r"(?:a?b?\b)*x",
            "(?:(?:a?b?){2}c?)*x",
            // A consuming body has no zero-width lap.
            r"(?:\ba|b)*x",
        ] {
            assert_opt(pattern, pattern);
            assert!(
                HirOptimizer::new().analyze(&raw(pattern)),
                "`{pattern}`: analysis"
            );
        }
    }

    /// A repetition of a never-matching class that may run zero times has a
    /// zero-width path, though `regex-syntax` gives it no minimum length.
    #[test]
    fn test_has_zero_width_path() {
        for (pattern, expected) in [
            ("", true),
            (r"\b", true),
            ("a", false),
            ("[a&&b]", false),
            ("[a&&b]*", true),
            ("[a&&b]+", false),
            ("a?b", false),
            (r"a?\b", true),
            ("a|", true),
            ("(?:a|b)+", false),
            ("(?:a|){2}", true),
            // No cached length below a never-matching class: the walk.
            (r"(?:[a&&b]|\b)", true),
            ("(?:[a&&b]|a)", false),
            ("[a&&b]?a", false),
            ("(?:[a&&b]*){3}", true),
        ] {
            assert_eq!(has_zero_width_path(&raw(pattern)), expected, "`{pattern}`");
        }
    }

    /// The plain walk that [`has_zero_width_path`] shortcuts with the
    /// cached minimum length.
    fn walk_zero_width_path(hir: &Hir) -> bool {
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => true,
            HirKind::Literal(lit) => lit.0.is_empty(),
            HirKind::Class(_) => false,
            HirKind::Capture(cap) => walk_zero_width_path(&cap.sub),
            HirKind::Concat(subs) => subs.iter().all(walk_zero_width_path),
            HirKind::Alternation(subs) => subs.iter().any(walk_zero_width_path),
            HirKind::Repetition(rep) => rep.min == 0 || walk_zero_width_path(&rep.sub),
        }
    }

    /// `hir` and every node below it.
    fn for_each_node(hir: &Hir, f: &mut impl FnMut(&Hir)) {
        f(hir);
        match hir.kind() {
            HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) | HirKind::Look(_) => {}
            HirKind::Capture(cap) => for_each_node(&cap.sub, f),
            HirKind::Repetition(rep) => for_each_node(&rep.sub, f),
            HirKind::Concat(subs) | HirKind::Alternation(subs) => {
                for sub in subs {
                    for_each_node(sub, f);
                }
            }
        }
    }

    /// The cached minimum length agrees with the walk on every node of a
    /// grammar of concatenations, alternations and repetitions over
    /// consuming, empty, zero-width and never-matching pieces, parsed as
    /// written and optimized.  Both branches of [`has_zero_width_path`]
    /// are reached, with both answers.
    #[test]
    fn test_has_zero_width_path_matches_the_walk() {
        const ATOMS: [&str; 8] = ["a", "ab", "", r"\b", "$", "[a&&b]", "(?:a|)", r"[a&&b]\b"];
        const QUANTS: [&str; 9] = ["?", "*", "+", "{0,2}", "{2}", "{2,}", "{1,3}", "{0}", "*?"];
        let mut small: Vec<String> = ATOMS.map(String::from).into();
        for atom in ATOMS {
            for q in QUANTS {
                small.push(format!("(?:{atom}){q}"));
            }
        }
        let mut patterns = small.clone();
        for x in &small {
            for y in &small {
                patterns.push(format!("{x}{y}"));
                let alt = format!("(?:{x}|{y})");
                for q in ["*", "+", "{2,}", "{0,2}"] {
                    patterns.push(format!("{alt}{q}"));
                }
                patterns.push(alt);
            }
        }
        // (cached length, answer) pairs seen, to check both branches run.
        let mut seen = [[0usize; 2]; 2];
        for pattern in &patterns {
            for hir in [raw(pattern), opt(pattern)] {
                for_each_node(&hir, &mut |node| {
                    let expected = walk_zero_width_path(node);
                    assert_eq!(
                        has_zero_width_path(node),
                        expected,
                        "`{pattern}`, node {node:?}"
                    );
                    let cached = node.properties().minimum_len().is_some();
                    seen[usize::from(cached)][usize::from(expected)] += 1;
                });
            }
        }
        for (cached, answers) in seen.iter().enumerate() {
            for (answer, &count) in answers.iter().enumerate() {
                assert!(
                    count > 100,
                    "cached length {cached}, answer {answer}: only {count} nodes"
                );
            }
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

    /// Every alternation of two of eight looks: 28 distinct zero-width
    /// members, more than [`MAX_PAIRWISE_BRANCHES`].
    fn distinct_zero_width_members() -> Vec<String> {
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
        let mut members = Vec::new();
        for (i, a) in LOOKS.iter().enumerate() {
            for b in &LOOKS[i + 1..] {
                members.push(format!("(?:{a}|{b})"));
            }
        }
        members
    }

    /// A long run of zero-width members loses every repeat: 28 distinct
    /// members, 10,000 times.
    #[test]
    fn test_dedup_zero_width_long_run() {
        let members = distinct_zero_width_members();
        let pattern = format!("x{}x", members.concat().repeat(10_000));
        let hir = opt(&pattern);
        let HirKind::Concat(subs) = hir.kind() else {
            panic!("expected a concatenation, got {hir:?}");
        };
        // `x`, the 28 distinct members, `x`.
        assert_eq!(subs.len(), members.len() + 2, "{hir:?}");
    }

    /// A run of 5,040 distinct members (alternations of four of ten looks,
    /// in every order) then a repeat of each: past [`MAX_PAIRWISE_BRANCHES`]
    /// members, each is looked up rather than compared with every earlier
    /// one, in the analysis and in the rewrite.  Comparing each with every
    /// earlier one would make about 10^7 comparisons.
    #[test]
    fn test_dedup_zero_width_run_in_linear_time() {
        const LOOKS: [&str; 10] = [
            r"\b",
            r"\B",
            "^",
            "$",
            "(?m:^)",
            "(?m:$)",
            r"\b{start}",
            r"\b{end}",
            r"\b{start-half}",
            r"\b{end-half}",
        ];
        let mut members = Vec::new();
        for (a, la) in LOOKS.iter().enumerate() {
            for (b, lb) in LOOKS.iter().enumerate().filter(|&(b, _)| b != a) {
                for (c, lc) in LOOKS.iter().enumerate().filter(|&(c, _)| c != a && c != b) {
                    for (_, ld) in LOOKS
                        .iter()
                        .enumerate()
                        .filter(|&(d, _)| d != a && d != b && d != c)
                    {
                        members.push(format!("(?:{la}|{lb}|{lc}|{ld})"));
                    }
                }
            }
        }
        let distinct = members.len();
        let pattern = format!("x{}{}x", members.concat(), members.concat());
        let mut optimizer = HirOptimizer::new();
        let hir = optimizer.optimize(raw(&pattern));
        let HirKind::Concat(subs) = hir.kind() else {
            panic!("expected a concatenation");
        };
        assert_eq!(subs.len(), distinct + 2);
        // The analysis compares the four branches of each member, 6
        // comparisons, 12 per distinct member.  The run adds one per
        // repeat, compared with its first occurrence in the rewrite (the
        // analysis stops at the first), the comparisons of the first
        // members, and hash collisions.
        let comparisons = optimizer.branch_comparisons;
        assert!(
            (13 * distinct..14 * distinct).contains(&comparisons),
            "{comparisons} comparisons"
        );
    }

    /// Each run of a concatenation is deduplicated on its own, past
    /// [`MAX_PAIRWISE_BRANCHES`] members too: a member of a later run equal
    /// to one of an earlier run stays.
    #[test]
    fn test_dedup_zero_width_runs_apart() {
        let members = distinct_zero_width_members();
        let first = members.concat();
        let second = members[..MAX_PAIRWISE_BRANCHES + 1].concat();
        let pattern = format!("x{first}x{second}{}x", members[0]);
        let HirKind::Concat(subs) = opt(&pattern).into_kind() else {
            panic!("expected a concatenation");
        };
        // `x`, the first run, `x`, the second run without its repeat, `x`.
        assert_eq!(
            subs.len(),
            members.len() + MAX_PAIRWISE_BRANCHES + 4,
            "`{pattern}`"
        );
    }

    /// A repeat goes however far back in its run its first occurrence is:
    /// compared one by one up to [`MAX_PAIRWISE_BRANCHES`] members, looked
    /// up past that.  The analysis finds it too.
    #[test]
    fn test_dedup_zero_width_far_apart() {
        let members = distinct_zero_width_members();
        assert!(members.len() > MAX_PAIRWISE_BRANCHES + 2);
        for distinct in [
            MAX_PAIRWISE_BRANCHES - 1,
            MAX_PAIRWISE_BRANCHES,
            MAX_PAIRWISE_BRANCHES + 1,
            members.len(),
        ] {
            let run = members[..distinct].concat();
            for repeat in [0, distinct - 1] {
                let pattern = format!("x{run}{}x", members[repeat]);
                assert!(
                    !HirOptimizer::new().analyze(&raw(&pattern)),
                    "`{pattern}`: analysis"
                );
                let HirKind::Concat(subs) = opt(&pattern).into_kind() else {
                    panic!("`{pattern}`: expected a concatenation");
                };
                assert_eq!(subs.len(), distinct + 2, "`{pattern}`");
            }
            // No repeat: the analysis keeps the run as written.
            let pattern = format!("x{run}x");
            assert!(
                HirOptimizer::new().analyze(&raw(&pattern)),
                "`{pattern}`: analysis"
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
        // Loops whose zero-width laps come out, or stay.
        const LOOP_WRAPS: [&str; 13] = [
            "(?:{}|a)*",
            "(?:{}|a)+",
            "(?:{}|a?)+",
            "(?:{}|a{0,2})+",
            "(?:{}|a){2,}",
            "(?:{}|a{0,2}| )*",
            // Sequences of parts that match the empty string everywhere.
            "(?:a?(?:{}| ?))*",
            "(?:(?:{}|a?) ?)+",
            "(?:(?:{}|a?)(?:{}| ?)){2,}",
            // Guarded laps.
            "(?:{}a?)*",
            "(?:a?{})+",
            "(?:{}(?:a )?{}| )+",
            "(?:{}a?){2,}",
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
        // The loops on either side of a basic item or an atom.
        let neighbours: Vec<&str> = ["a", " ", "a?", ""].into_iter().chain(ATOMS).collect();
        for atom in ATOMS {
            for wrap in LOOP_WRAPS {
                let looped = wrap.replace("{}", atom);
                for n in &neighbours {
                    patterns.push(format!("{looped}{n}"));
                    patterns.push(format!("{n}{looped}"));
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
            let printed = opt(pattern).to_string();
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
