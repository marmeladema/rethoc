# Bug 83: Tier 4 drops start assertions after `$`

## Bug summary

A **matching** bug in Tier 4 (counter programs).  Compilation is not
affected.

- **Pattern**: `(?:(?:ab){1,40}c){0,5}$^`, default settings
- **Input**: `""`
- **Expected**: match (`regex` and the NFA agree)
- **Actual**: no match
- **Affected tier**: Tier 4, selected automatically: here in the default
  configuration (the inner count does not unroll), and for
  `(?:b{1,3}){0,3}$^` with the counters kept (`max_unroll_states: 0`;
  with the defaults that one unrolls and runs on Tier 1).
- **Same cause**: `b{0,2}$^`, `b{0,2}\z\A` and `b{0,2}$(?m:^)` on `""` with
  unrolling off, `b{0,50}$^` on `""` with the defaults (all run on Tier 2
  when selected automatically, so only a forced Tier 4 was wrong), and
  `$(?m:^)` after a final `\n`: `(?:b{1,3}){0,3}$(?m:^)` on `"\n"` or
  `"b\n"`, and `(?:(?:b{1,3}\n){1,3}){1,2}$(?m:^)` on `"b\n"`, where the
  `\n` is consumed by the pattern.  `b{0,2}^`, `b{0,2}$` and `b{0,2}$$`
  were right.

## Root cause

Tier 4 handles `$` by tracing what follows it separately
(`Tier4DfaCache::trace_end_iterative`): the sub-program reached through a
`$` reports `EmitMatchAtEnd`, a match if the input ends at that position.
In that trace, every assertion other than `$` was dropped, on the comment
"`^` / `(?m:^)` cannot pass here".  But the trace is evaluated at the
position of the closure that reached `$`.  At position 0 (the start
closure) `^` holds, so `$^` matches the empty haystack; after a `\n`,
`(?m:^)` holds, so `$(?m:^)` matches at the end of `"\n"`.

The main closure (`epsilon_closure_with_program`) already decides start
assertions from `at_start` and the previous byte, through
`AssertKind::eval`; the `$` trace did not receive them.

## Fix

`trace_end_iterative` takes the closure's `at_start` and `prev_byte` and
evaluates `$`, `^` and `(?m:^)` with `AssertKind::eval(at_start, true,
prev_byte, None)`: at end of input, at that position.  Other assertion
kinds are not eligible for Tier 4; they keep the main closure's
`debug_assert!`.  No transition or DFA state changes shape: the program
of each transition was already computed from the byte that leads to it,
and the byte classes already separate `\n` for `(?m:^)`.

Checked with `rethoc brute` (every eligible engine, the three
configurations, inputs over `b`, `\n`, `a` up to length 5) on 84 patterns:
six counted prefixes (`b{0,2}`, `(?:b{1,3}){0,3}`, ...) followed by
fourteen assertion sequences (`$^`, `$(?m:^)`, `(?:$^){1,3}`,
`$(?:^|b)`, ...).  Before the fix, Tier 4 was wrong in 100 of the 252
runs (a pattern in one configuration; 50 patterns); after it, no engine
but Tier 3 disagrees with the NFA and the regex crate.  The
`match_tests!` entries fail without the fix; the last one also fails when
only the closures after a consumed byte keep the old trace.

## How it was found

The A/B fuzz of the zero-width loop rewrite (`plans/zero-width-repeats.md`,
section 12) checks every eligible engine; tier 0 was right and Tier 4 was
not, with or without the rewrite.  Both plans for that rewrite route more
patterns to Tier 4 (for example `(?:\b|(?:b{1,3}){1,3})*$^`), so this fix
is their prerequisite.

## What made it hard

- `$^` matches only the empty haystack, and `$(?m:^)` only a haystack
  ending in `\n`: the differential tools try the empty input, but no
  sweep family puts a start assertion after `$`, and random patterns
  rarely do.
- In the automatically selected configuration, most such patterns run on
  Tier 1 or Tier 2; Tier 4 is only chosen for nested counters that stay
  counters (an inner count too large to unroll, or unrolling off).  No
  `match_tests!` entry ran Tier 4 on such a pattern in the default
  configuration.
- The comment stated the wrong reasoning as a fact (start assertions
  "cannot pass" at end of input), true only after a non-`\n` byte.

## Still wrong, not fixed here

Tier 3 (never selected automatically, known unsound) matches `b{0,2}$^`
and `b{1,3}$^` against `b` with unrolling off: it decides `$` by whether a
match is reachable after it (`can_reach_match`) and ignores the start
assertion behind it.  The `match_tests!` entry for `b{0,2}$^` carries
`tier3_broken: true`.

## Tooling ideas

- An assertion-sequence family for `rethoc sweep`: two or three
  assertions in a row (`$^`, `$(?m:^)`, `\b$`, ...) after a counted
  repetition, on inputs including `""` and `"\n"`.
- One evaluation of an assertion chain shared by the main closure and the
  `$` trace, so the two cannot disagree on which kinds pass.
