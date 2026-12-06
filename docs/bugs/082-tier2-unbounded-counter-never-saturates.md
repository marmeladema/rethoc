# Bug 82: Tier 2 keeps every instance of an unbounded counter

## Bug summary

A **matching** bug in Tier 2.  Compilation is not affected.  Two symptoms,
one cause, both with the default settings.

- **Wrong answer past 4 GiB**
  - **Pattern**: `a.{100,}c`
  - **Input**: `a`, then N bytes of `x`, then `c`, fed in 1 MiB chunks
  - **Expected**: a match for every N >= 100 (`regex` agrees)
  - **Actual**: N = 2 MiB and N = 2^32 - 200 match; N = 2^32 + 49 and
    N = 2^32 + 200 do not.
  - **Affected tier**: Tier 2 (selected by default).
- **Memory grows with the input**
  - **Pattern**: `a.{100,}c`, run by `rethoc grep` over a run of `a`
  - **Actual**: peak RSS 168,756 KiB on 32 MiB and 332,752 KiB on 64 MiB,
    against 37,700 KiB and 70,088 KiB for `a.{100,200}c` (the file buffer
    alone).  About 4 bytes per seeding byte, without limit: per-byte work
    is bounded but the state is not (invariant 3, and at scale 4).
  - **Affected tier**: Tier 2.
- **Which patterns reach it**: an `X{n,}` with a fixed-length body that
  is not unrolled (and `n` within `max_repetition`, 1000 by default): with
  the defaults `n >= 32` for a one-byte body
  (`a.{32,}c`, `user=\w{100,}`), fewer for longer bodies
  (`a(?:xy){20,}c`, `(?:%[0-9a-f]{2}){50,}`).  `.*`, `.+` and small `{n,}`
  are plain loops on Tier 1.  With `RegexConfig::decompose_unbounded`
  (off by default) the count is bounded (`X{n-1}X+`) and the bug does not
  occur.

## Root cause

`CounterState::populate` stored `max: spec.max as u32`.  For `{n,}`,
`spec.max` is the `usize::MAX` sentinel; the cast turned it into
`u32::MAX`, and from there on the counter was treated as `{n,4294967295}`:

- `CounterState::increment` dropped the oldest instance of the phase once
  `oldest >= max`.  After 2^32 - 1 increments the one instance seeded by
  `a` expired, and the `c` found nothing to break.
- Nothing else ever expired an instance, so every seed added one to the
  phase's ring of deltas.  On a run of `a` each byte seeds: the ring held
  one 4-byte delta per byte of the run, doubled when full.

Bug 61 fixed the same idea for the NFA and Tier 4 (`counter_step` saturates
at `min`).  Its post-mortem says Tier 2 and Tier 3 "keep counts in their
own structures and were not affected".  For Tier 2 that was wrong: it has
no value per thread, so the closure did not loop, but one instance per
start position is exactly the second symptom of Bug 61.

## Fix

For an unbounded counter only the oldest instance of a phase is
observable: all instances of a phase increment together, the break test
reads the oldest value only, nothing expires, and every reset clears a
whole phase (`reset_counter`, `reset_active_phase`, `reset`).  So each
phase keeps one instance:

- `UNBOUNDED = u32::MAX` names the sentinel on `CounterMeta::max`;
  `populate` maps `usize::MAX` to it explicitly instead of through the
  truncating cast.
- `CounterState::increment`: for an unbounded counter, add one while the
  value is below `min`, then stay; `can_break = value >= min`; no expiry.
  The bounded path is unchanged.
- `CounterState::seed`: into an empty phase, an instance with value
  `initial_value.min(min)`; into a live phase, nothing.  This relies on
  two invariants, checked in the code and stated in a comment there: the
  only removal of an oldest instance that keeps younger ones is the expiry
  at `max`; and a seed is never larger than the phase's youngest value
  (every seed, pre-seed and start seed has the value 0;
  `alloc_new_with_value` already assumes it).  Debug builds assert the
  second, and that an unbounded phase holds one instance when it
  increments; the first has no assertion.
- An unbounded phase reserves one ring entry instead of 4096.
- The `--debug` trace prints an unbounded phase as
  `c0: oldest=N (unbounded, saturates at MIN)`.

After the fix, the 4 GiB reproduction matches for all four lengths, and
`a.{100,}c` peaks at 37,400 KiB on 32 MiB and 70,240 KiB on 64 MiB, the
same as the bounded pattern.  The reproduction (an integration test
feeding 2^32 + 200 bytes, about 140 s in release) is not in the tree.
The `match_tests!` entries use short inputs, on which the old code gave
the same answers: they guard the new path but would pass without the
fix.  The `CounterState` unit tests are the ones that fail without it:
after thousands of seeds and increments a phase holds one instance, at
`min`, and its ring did not grow.

The unbounded test sits in front of the bounded path of every Tier 2
increment.  Callgrind against `main` (`reengage_profile`,
`tier1_assertions_profile`, `tier2_profile`, 82 cases): no regression; the
largest change is +2.3% instructions on `tier2_overlap_mixed_lengths`
(bounded counters).

## Other engines on the same patterns

Checked with `rethoc grep --tier N` / `--grouped-nfa` on runs of `a` (1,
4, 32 and 64 MiB, under a 300 s cap) and by reading the increment code:

- **NFA, Tier 4, grouped NFA**: no symptom.  Values saturate at `min`
  (`counter_step`; the grouped NFA's domain is `0..=min`), memory stays at
  the file buffer.
- **Tier 3** (not selected automatically): memory stays flat, because
  instances are capped at `UNBOUNDED_INSTANCE_CAP` (4096) per counter.
  But values are `u32` with `max` truncated to `u32::MAX` and never
  saturate, so by the same reasoning it would drop the instance past
  2^32 increments; at its speed on this pattern that could not be run.
  Its time is superlinear in the run length on `a.{100,}c`: 0.11 s for
  1 KiB of `a`, 0.73 s for 2 KiB, 5.5 s for 4 KiB, 21.6 s for 8 KiB
  (`a.{100,200}c`: 0.28 s for 16 KiB), the same on `main`.  Not fixed
  here: Tier 3 is to be redesigned.

## Bounded values past `u32::MAX`

`min` and `max` are cast to `u32` for bounded counters, and `UNBOUNDED` is
`u32::MAX`.  Before the repetition limit was applied to every count and
counter (commit "Compiler: one repetition limit, checked on every count
and counter"), merging adjacent repetitions skipped `max_repetition`: with
`max_estimated_states` raised, `x.{0,3000000000}.{0,3000000000}y` gave a
Tier 2 counter with `max` 6,000,000,000, truncated by the cast, and
`x.{0,2147483647}.{0,2147483648}y` one with `max` exactly `u32::MAX`, which
this fix would have read as unbounded.  Every finite count is now at most
`MAX_REPETITION_LIMIT` (`u32::MAX - 1`), so both casts are exact and the
sentinel cannot collide; `CounterState::populate` asserts it in debug
builds.

## How it was found

While examining the decomposition of `X{n,}` into `X{n}X*` (now
`RegexConfig::decompose_unbounded`, as `X{n-1}X+`), which replaces the
unbounded counter with a bounded one and a loop.

## What made it hard

- The wrong answer needs more than 4 GiB in one run.  The differential
  tools and the tests use inputs of a few bytes to a few KB, where the
  answers are right.
- The memory growth gives right answers.  It only shows in RSS or in the
  number of instances per phase.
- The cast hid the sentinel: `u32::MAX` looks like a legitimate bound, and
  the ring growing on demand looked like a design feature (a test,
  `test_prepare_ring_grows_for_unbounded`, checked that it grew).
- Bug 61's post-mortem stated that Tier 2 was not affected.

## Tooling ideas

- A per-tier probe of state size against run length: feed 1, 2, 4, 8 MiB
  of a seeding byte and report live instances (or RSS) per tier.  It
  would have caught this and the Tier 3 timing above.
- An explicit type for repetition bounds (`Option<u32>` or an enum)
  instead of a `usize::MAX` sentinel that every engine converts on its
  own.
- A debug assertion that the number of instances per phase is bounded by
  the pattern (`max` for bounded counters, 1 for unbounded ones).
