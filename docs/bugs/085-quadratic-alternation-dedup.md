# Bug 85: deduplicating alternation branches is quadratic

## Bug summary

A **compile-time** bug: compilation of a wide alternation takes time
quadratic in its number of branches, before any compile limit applies.
Matching is not affected.

- **Pattern**: `x000000y|x000001y|…`, k distinct branches
- **Expected**: compiled, or rejected by the compile limit, in time
  linear in the pattern
- **Actual**, release build, default settings: k = 12,000 (108 KB) is
  rejected by `max_estimated_states` after 0.49 s; k = 200,000 (1.8 MB)
  after 234 s.  With the limit raised, k = 100,000 took 190 s, a third of
  it here (the rest in the byte-table pass, Bug 86).
- **Affected**: every engine; the cost is in `parse_hir`, which every
  build, the estimate and the CLI go through.

## Root cause

`hir_optimize::dedup_branches` removed duplicate branches by comparing
each branch with every earlier one (`subs[..i].iter().any(...)`), and
removed a duplicate with `Vec::remove`: O(k²) `Hir` comparisons and
moves.  It runs in `parse_hir`, before `estimate_nfa_states` can reject
the pattern, so the default compile limit does not bound it.  An untrusted
pattern could hold a compile for minutes (AGENTS.md, invariant 2).

## Fix

The branches go through an `IndexSet` (insertion order, first occurrence
kept, as before) of `BranchKey`, a wrapper that compares with `Hir`'s
`PartialEq` and hashes with `structural_hash`.  `regex-syntax` does not
implement `Hash` for its HIR (0.8.12, and its `master` as of 2026-12-16),
so `structural_hash` walks the node kinds; it must give equal values to
equal trees, which a test checks on expressions written in different ways
that parse to the same tree.  The hasher is `ahash::RandomState`, seeded
at random, so a pattern cannot be built in advance to make every branch
collide; the result does not depend on the seed.

After the fix k = 12,000 is rejected in 0.02 s.  Tests: 200,000 branches
of which half repeat, counting the comparisons (about 102,500, against
10^10 for the old loop: a time limit alone was not enough, the old loop
passes the test's time cap in a release build); duplicates far apart.
Nested alternations hash their branches again at each level, O(size ×
depth) with the depth bounded by the parser's nesting limit.

## How it was found

Checking the complexity of the zero-width loop rewrite
(`plans/zero-width-repeats.md`, step 1) by timing patterns at the
nesting limit; a wide alternation was timed for comparison, and a flat
profile showed `dedup_branches` and `Hir::eq`.

## What made it hard

- Real rule sets have alternations of tens or hundreds of branches,
  where the quadratic term does not show.
- The CLI takes the pattern as one argument, limited to 128 KiB by the
  kernel; patterns large enough to take seconds need a program that reads
  them from a file.

## Tooling that would have helped

A compile-time sweep: generated patterns of growing width and depth
(alternations, concatenations, nesting), timed per size, failing when the
time grows faster than the size.  The related builder pass is Bug 86.
