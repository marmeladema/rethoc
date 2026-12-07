# Hot-loop kernels: a recipe

A *kernel* here is a small loop that takes the common case of a hot path
with all of its state in local variables, and hands every other case back
to the general code.  The general code stays the single definition of
what a step does; the kernel is a second way to run it, not a second
implementation.

The worked example is the Tier 2 live run (`LiveRun` in
`rethoc-engine/src/dfa/tier2/mod.rs`): a regex with one counter whose
body is one byte long, such as `a.{0,1000}c`, while an instance is live.
Under the same build profile, `control_tier2_live_counter` went from
46.99M to 21.56M instructions and from 26.3 ms to 14.7 ms.

## When it applies

- One case dominates a bench or a corpus, and its loop goes through
  code written for the general case.  In the OWASP CRS corpus all
  eight Tier 2 patterns have the shape of the live run.
- The general step keeps more values alive than there are registers, or
  reads its state through several levels of `self`.  `scripts/perf.py
  lines` shows the loads and spills per source line.
- The time of the case changes when unrelated code or the build profile
  changes.  That is the sign of a loop whose registers are shared with
  its surroundings.

If none of these holds, a kernel adds code and nothing else.

## The shape

1. **State by value.**  A small struct holds what the loop needs:
   scalars copied out of the matcher, and slices.  `run(self)` unpacks
   it into locals and returns the scalars that changed.  A constant
   assertion bounds its size (`LiveRun`: twelve words), because past the
   register budget the compiler spills again.
2. **An adapter out of line.**  An `#[inline(never)]` function builds
   the struct from the matcher, calls `run`, and writes the result back
   (`Tier2DfaMatcher::live_run`).  The kernel's code then does not
   depend on its caller.
3. **Entered from the slow branch.**  The scanning loops never test for
   the kernel before a byte.  It is entered from the branch that already
   left the fast path (`counted_run`), and the test for it is hoisted
   out of that branch's loop with a constant generic (`counted_loop`).
4. **Decline, do not handle.**  Before each edge the kernel asks
   `can_take`; a rare edge (not computed yet, several seeds, a ring that
   must grow) stops the run and the general step takes that byte.
5. **One definition of the semantics.**  The arithmetic lives on a
   `Copy` struct both paths use (`Instances`); the order of operations
   on an edge is one generic function (`Transition::apply` over the
   `EdgeCounters` trait), implemented by the general state and by the
   kernel's state.
6. **A test that both paths agree.**  The same inputs with the kernel
   switched off must leave the matcher in the same state
   (`assert_live_run_agrees`), next to the usual cross-tier tests.

## Steps

1. Pick the case and record where it stands: `scripts/perf.py gate` and
   `scripts/perf.py wall <bench>:<case>`.
2. Find what the loop spends: `scripts/perf.py lines <function> <case>`.
3. Write the kernel by hand first, with the arithmetic spelled out.  It
   gives the number a shared version has to approach.
4. Replace the copies with the shared definitions, one at a time,
   measuring each.
5. Run `gate` and `wall` on every case of the tier, not only on the
   target, and the tests byte by byte.
6. Check what was compiled: `scripts/perf.py asm <function>` for the
   kernel and for the loops around it.

## What the measurements taught

- **Instruction counts are not time.**  A call that is never taken,
  inside the general loop, left the count unchanged and cost 8% on the
  clock (`tier2_overlap_mixed_lengths`, 2.62 ms against 2.39 ms).
- **A call per byte is visible.**  The general step called once per live
  byte cost 11% in instructions on a pattern with two counters; it
  became a loop that keeps the bytes while an instance is live.
- **A test in the scanning loop is paid by every pattern.**  Testing for
  the kernel at the top of the prefiltered loop cost seven instructions
  per byte on a case that never has a live instance.
- **Sharing has a price, and it can be measured.**  The kernel written
  out by hand took 13.1 ms, with the shared arithmetic 13.9 ms, with the
  shared edge 14.7 ms.  One definition was preferred each time; the
  hand-written number says what was given up.
- **Small expressions matter in a loop this tight.**  A room test
  written as two comparisons cost some twenty instructions per seeding
  byte; written as one, it did not.  Handing the next state to a closure
  was cheaper than returning it.  A loop over a list known to hold at
  most one entry stays a loop unless the cases are spelled out.
- **One codegen unit moves the boundaries.**  With fat LTO the inliner
  merged every engine into `AnyMatcher::chunk` and `finish` (`finish`:
  129 instructions to 965), and short streams of Tier 1 and Tier 2 took
  7% and 11% more instructions.  A boundary that matters is stated with
  an inline attribute and a comment, not left to the profile.
- **Which side of a boundary a test is on matters.**  A chunk fed to a
  finished stream cost 25 instructions while the test for it sat inside
  a function that saves six registers on entry, and one test once it
  was inlined into the caller (`bench_bytewise`).
- **Out of line is not always the stable choice.**  Tier 1's scan as a
  function of its own cost 27% more instructions fed byte by byte: on
  `main` the caller's loop contained it.
- **Code over the register budget moves with its surroundings.**  The
  general counted step lost 7% in instructions on a two-counter pattern
  when an unrelated function body moved, and stopped moving once its
  loop was a function of its own (`counted_loop`).  Then a saving in it
  stays: advancing only the counters with several phases gave 7% back.

## What it does not cover

- The kernel is selected by one flag computed at compile time
  (`live_run`).  A second kernel would need a selection that names the
  shape, not a second flag.
- One byte per `chunk` call cannot use a run: a live single counter fed
  byte by byte takes the general step for every byte.
- Nothing checks the compiled code in CI beyond the size assertion; the
  `asm` and `wall` comparisons are run by hand.
