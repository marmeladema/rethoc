# Bug 84: Tier 4 grows its cache on every byte once nothing is left

## Bug summary

A **resource** bug in Tier 4 (counter programs): answers are right, but
memory grows with the input, against invariant 3 (per-byte work and state
bounded by the pattern) and invariant 4 (a match-time blow-up is a bug).

- **Pattern**: `^(?:(?:ab){1,40}c){1,5}d`, default settings (Tier 4 is
  selected: the inner count does not unroll)
- **Input**: one 5 MiB line of `x`
- **Expected**: memory independent of the input length
- **Actual**: `rethoc grep -q` peaks at about 337 MB RSS, against 11 MB
  with `--tier 0`; about 64 bytes per input byte here, more for other
  patterns (`(?:^(?:ab){1,40}c){1,5}d`: 746 MB), kept in the
  `MatcherMemory` for the next stream.
- **Which patterns reach it**: Tier 4 regexes whose start cannot begin
  again after a byte: anchored at the start of input (`^`, `\A`), at a
  line start (`(?m:^)`) on bytes other than `\n`, or starting with `$`
  (`$(?:(?:ab){1,40}c){1,5}d`: 337 MB).  Regexes that can start at every
  byte never got there (9 MB on the same input).

## Root cause

When a transition left no NFA state and no match, `populate` returned the
`DfaStateId::DEAD` sentinel instead of interning a state.  `transition` and
`transition_direct` did not look the sentinel up in the table: they called
`populate` again for every byte.  Each call appended a counter program, a
`seed_emit_origins` entry and an origin table, which nothing ever removed.

Tier 1 interns the empty state like any other (`Tier1DfaCache::tagged`
asserts it) and Tier 2 caches a row for its DEAD state; Tier 4 was the
only one to recompute it.

## Fix

- `prepare` interns the empty state (no NFA state, no match) next to the
  start state and records it as `empty_id`.  `populate` interns whatever
  it computes, the empty set included, so every transition is cached and
  the cache is bounded by states times byte classes, as for other states.
  The `from == DEAD` branches of the two transition functions are gone;
  `DEAD` only marks an unprepared cache.
- A regex anchored at the start of input cannot match once it stands on
  the empty state: no counter context is left (contexts sit on the NFA
  states of the current state) and the seed closure is empty after a
  byte (`start_anchored`: every match begins with `\A`; `populate`
  asserts in debug builds that this seed reaches no NFA state and no
  match, though its program may still open a counter, as in
  `(?:^a{1,40}b){1,5}`).  The matcher keeps that state as `stop_at` and
  `chunk` returns there without stepping, as Tier 2 does
  (`clear_for_dead`).  `finish`
  needs nothing more: the empty state has no `$` match, so `match_at_end`
  is already false.  For other regexes `stop_at` is `DEAD`, which the
  matcher never stands on.
- `Debug` shows `empty_id`, the table counts and `stop_at`; the `--debug`
  trace marks the stop (`stopped`).

On the 5 MiB line: 11 MB and 0.00 s for the anchored pattern (it stops at
the first byte), 11 MB and 0.03 s for `(?m:^)(?:(?:ab){1,40}c){1,5}d`,
against about 337 MB and 0.42 s before.  The stop only fires on the empty
state: an anchored regex whose counter contexts all died on a non-empty
state (counter values are not part of the state) keeps stepping, through
cached transitions, as before.

## Tests

- `test_empty_state_does_not_grow_the_cache` (`tier4.rs`): a `(?m:^)`
  regex stays on the empty state over 5,000 stepped bytes (9,000 fed), in
  both table layouts
  (one column per byte, byte classes); the numbers of states, programs and
  origin tables do not change, and a line can still match after.  It
  fails when the empty state's transitions are recomputed (5,011 programs
  instead of 11).
- `test_anchored_regex_stops_on_the_empty_state`: an anchored regex stops
  on the empty state and computes no transition for the bytes after it.
  It fails without the stop.
- `match_tests!` entries for `^`-anchored, `^…$` and `(?m:^)` regexes on
  Tier 4 by default, including a line that starts after `\n`, and
  `(?:^a{1,40}b){1,5}`, where a counter opens before the `^`.  The review
  found that an earlier form of the debug assertion (an empty seed
  program) panicked on it; nothing in the tests, sweeps or fuzz range
  generated such a pattern.

`rethoc brute --skip-tier 3` on 120 anchored and line-start patterns
(three configurations, Tier 4 selected in 192 of the 360 runs, inputs over
`a`, `b`, `x`, `\n` up to length 6), also with byte classes forced and the
minimum DFA state cap: no mismatch.

## How it was found

By the review of Bug 83 (PR #57), which measured RSS on long inputs for
the patterns that fix made reach Tier 4.

## What made it hard

- Answers are right.  The differential tools and the tests use inputs of
  a few bytes, where the growth is invisible.
- The sentinel looked like an optimisation ("nothing to do here"), and the
  per-byte `populate` call cost time but no wrong answer.
- Tier 4's cache has no state cap, so nothing reported a table growing
  past its expected size.

## Tooling ideas

- A per-tier probe of cache sizes against input length (the idea of Bug
  82 for counter instances): feed 1, 2, 4, 8 MiB and report table sizes.
- A debug assertion in each tier that a transition is only computed once
  per (state, byte class) between evictions.
