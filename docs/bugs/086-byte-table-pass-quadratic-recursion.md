# Bug 86: the byte-table pass is quadratic and overflows the stack

## Bug summary

A **compile-time** bug in the NFA builder: the pass that turns
alternations into byte tables takes time quadratic in the number of
branches, and recurses once per branch.  Matching is not affected.

- **Pattern**: `x000000y|x000001y|…`, k distinct branches, compiled with
  `max_estimated_states` raised above the pattern's estimate (about 9
  states per branch)
- **Expected**: compiled in time linear in the pattern
- **Actual**, release build: k = 20,000 aborts with a stack overflow on a
  512 KiB stack (about 10,700 frames of 49 bytes); k = 100,000 takes
  190 s on the main thread (two thirds of it here, the rest in Bug 85).
  Extrapolated: an abort from about 42,000 branches on a thread with
  Rust's default 2 MiB stack, about 170,000 on an 8 MiB main thread.
- **Affected**: every engine (the pass runs in `RegexBuilder::build`).
  With the default `max_estimated_states` (2,048) the NFA is too small to
  show it; a caller that raises the limit is exposed.

## Root cause

`optimize_byte_tables` visits every `Split` and calls
`collect_byte_leaves` on it, which walks the `Split` chain below,
recursively, left side first.  `hir2postfix` builds an alternation as a
left fold, `Split(Split(Split(a, b), c), d)`, so the walk from each
`Split` goes down the whole chain before it meets a leaf and can fail on
a non-`Byte` leaf or a repeated byte.  From every `Split`: O(k²) time,
and recursion k deep.  A stack overflow aborts the process: compilation
must not do that on any pattern (AGENTS.md, invariant 2).

## Fix

`RegexBuilder::byte_chains` decides, for every state, whether it is a
byte chain (what `collect_byte_leaves` accepts: a `Byte` leaf without
`out_exit`, or a `Split` whose sides are byte chains with no byte in
common), in one iterative pass over the states with an explicit stack and
the set of bytes of each chain.  A `Split` met again while its sides are
being decided is on a cycle and is not a chain.  `optimize_byte_tables`
skips the `Split`s that are not chains and walks the others as before; a
byte chain has at most 256 distinct leaves, so that walk is short.  The
decision is taken before any table is built: a table is not a `Byte` leaf,
so a state that is not a chain at that point is not one later either, and
the others are walked on the states as they are then.  The tables built
are the same: no `memory:` value changes.

After the fix k = 100,000 compiles in 1.7 s, 20,000 in 0.29 s.  Test:
k = 20,000 compiled and matched on a thread with a 512 KiB stack; it
overflows without the fix.

## How it was found

Timing wide alternations while looking at Bug 85; a flat profile showed
`collect_byte_leaves` first, and `ulimit -s` then showed the recursion
depth growing with the number of branches.

## What made it hard

- The default compile limit keeps NFAs small, so neither the quadratic
  time nor the recursion depth shows in the tests or the corpora.
- Only the main thread was timed at first; its 8 MiB stack hides the
  recursion until about 170,000 branches.

## Tooling that would have helped

The compile-time sweep of Bug 85, run with a raised compile limit and on
a thread with a small stack.

## Related

Unreachable byte tables built by the same pass for the interior `Split`s
of a chain: Bug 87.
