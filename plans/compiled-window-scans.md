# Compiled control: window scans

Status: plan, not started. Written against `8fd32a5` (2026-12-20),
brought up to date with `a49caa0` (2026-12-21); the fixture of step 3
corrected on 2026-12-22.
A workstream of issue #65 (literal prefilters and scans), for the
compiled control variant only. It uses the kernels of
`plans/pair-search-kernels.md` from its step 2 on (`memmask_pair` and
`memclass_pair_at`, on `main` since PR #75 for x86_64), and nothing
from the default engines.

## 1. What it adds

A scan state looks for the bytes that leave it (its *needles*), and
steps from each one. Where such a byte is frequent and the match is
not, the stream stops for nothing: in `foobar` over a text with an `f`
every 70 bytes, or over `fxfx…`.

A *window* of a scan state is the set of k-byte words that the stream
cannot skip. The stream looks for two bytes of a window instead of one
needle, and stops only where both fit. The needles are the windows of
one byte, and the pairs of a shared scan are close to the windows of
two; this plan takes the same idea to k bytes.

Windows are read off the table, not off the pattern. So they exist for
any scan state, not only the start: the state after `foo` in `foo.*bar`
gets the window `bar`.

From the issue's table, the rows this is for (GB/s, 1 MiB whole):

| Fixture | Pattern | compiled today | `regex-automata` meta |
|---|---|---|---|
| `control_tier1_literal_text` | `foobar` | 3.76 | 19.1 |
| `gap_text` | `foo.{0,100}bar` | 3.7 | 22.8 |
| `tier3_rule_text` | `(?i)(select\|union\|insert)…` | 0.98 | 3.50 |
| `lines_132` | `(?m)^foo` | 12.7 | 24.8 |
| `literal_dense`, `tier2_dense_candidates` | `foo…` over `f`/`x` | 0.63, 0.51 | 24.6, 28.0 |
| `word_text` (part 2) | `\bfoobar\b` | 5.87 | 19.1 |

Not in scope:

- Inner literals of the pattern, and the issue's searchable states. A
  window belongs to one scan state and what follows it in the table.
- Scans for states that have none today (a state that too many bytes
  leave). The window of such a state could still be rare; that is a
  later question.
- Register states and their runs.

## 2. Windows of a scan state of its own

Take a scan state `s` that is not shared: every byte but its needles
keeps it. Write `after(w)` for the state the table leads to from `s`
over the bytes `w`.

**Definition.** A word `w` of k bytes is *quiet* when
`after(w) == after(w without its first byte)`: once the k bytes are
read, it no longer matters whether the stream was in `s` before the
first of them or after it. The window of depth k of `s` is the set of
words that are not quiet. For k = 1 it is the needles.

**Claim 1 (skipping).** The stream is in `s` at position `r`. If the
words at `r`, `r + 1`, …, `p - 1` are all quiet, then from position
`p + k - 1` on the stream is in the state it would be in had it been in
`s` at `p`.

*Proof.* Let `V(q, i)` be the state at `i` of a stream that is in `s`
at `q`. The word at `q` being quiet says `V(q, q + k) == V(q + 1, q + k)`,
and two streams in the same state stay together, so
`V(q, i) == V(q + 1, i)` for every `i >= q + k`. Chaining from `r` to
`p - 1` gives `V(r, i) == V(p, i)` for `i >= p - 1 + k`. ∎

So the stream may look for the first word of the window, at `p`, and go
on from `p` in `s` with table steps. Between `p` and `p + k - 1` its
state can differ from the true one; from there on it is exact. Looking
for a superset of the window only stops more often.

**Claim 2 (end of a chunk).** A search only reports a word that lies
whole in the chunk, which ends at `n`.

- A hit at `p` has `p + k <= n`, so the state is exact before `n`.
- Without a hit, the words at `r` to `n - k` are quiet. The stream goes
  on from `n - k + 1` in `s`, and by claim 1 it is exact at `n`.

So the last `k - 1` bytes of a chunk are stepped, and the state kept
between chunks is the one stepping every byte would give. No byte is
kept.

A word cut by the end of the chunk is never taken for a hit. Going on
from a cut word at `p > n - k + 1` would skip the words between
`n - k + 1` and `p`, which are cut too and were never shown quiet.
(`ac$|cbd`, window `cbd`, tested at its first and last bytes, on the
chunk `zac` then the end: the `c` is a cut word; going on from it in
`s` loses the `a`, and with it the match of `ac$`.)

**Claim 3 (other scans meanwhile).** Before `p + k - 1` the stream may
reach a scan state, the same or another, and scan from it, in a state
that is not the true one. Let `e` be the position from which the
stream's states are the true ones: `e = p + k - 1` after a hit at `p`.

*Proof.* What the stream does is a function of its own state and the
bytes. A later search, from a scan state `s'` with depth `k'`, is a
skip of the stream as it runs: by claim 1 its hit at `p'` makes the
stream's states from `p' + k' - 1` on those it would have had without
that skip, which are the true ones from `e` on. So `e` becomes
`max(e, p' + k' - 1)` on a hit, and `n` without one (claim 2). In both
cases the state at `n` is the true one. ∎

`MATCH` and `DEAD` keep themselves. The stream may reach `MATCH`
earlier or later than the true stream within a chunk (in `a` with a
window of depth 2, `aa` is quiet: over `aaaa` the stream only sees
`MATCH` in the tail). The state at the end of each chunk is the same,
and nothing reports where a match was found: `chunk` returns nothing
and `finish` a boolean.

**Claim 4 (registers).** In a plan with register states, let `d(s)` be
the fewest bytes that lead from a scan state `s` to a register state.
Scan states are never register states (`scans_of` only looks at plain
states), so `d(s) >= 1`. If every window has depth `k <= d(s)`, then no
step before `e` is made from a register state, by the true stream or by
the stream as it runs; so no step in a stretch where the two differ
reads or writes a register, skipped or not.

*Proof.* For one search: the words from `r` on being quiet, the true
state at `i < p + k - 1` is `V(q, i)` for `q = max(r, i - k + 1)`
(claim 1), a state reached from `s` by fewer than `k` bytes; so is the
stream's, which was in `s` at `p`. None is a register state. When a
second search starts from `s'` before `e`, the same holds for it with
`k' <= d(s')`, both for the stream as it runs and for the stream
without that skip; up to the new `e` neither is in a register state. ∎

For `foo.{0,100}bar` the state after `foo` is a register state (its
steps seed the gap), so `d = 3` and the window is `foo`.

### Computing it

Follow two streams together, one a byte ahead: a *pair* `(a, b)` of
states, `a = after(w)` and `b = after(w without its first byte)`.

- Depth 1: for each byte class `c` that leaves `s`, the pair
  `(successor(s, c), s)`.
- A step on class `c` leads `(a, b)` to `(successor(a, c),
  successor(b, c))`.
- A pair with `a == b` is quiet for good and is dropped.

The words of the window of depth k are the paths of k classes that
keep their pair. The construction keeps, level by level, the set of
live pairs and the classes that lead to them.

Limits (invariant 2), all constants:

- `WINDOW_DEPTH` = 16 levels;
- `WINDOW_PAIRS` live pairs a level (first value 32); the level that
  would pass it is not built, and the window stops at the one before.
  If the first level passes it, the state has no window and keeps its
  needles;
- in a plan with register states, the depth of claim 4: once a live
  pair of a level holds a register state, no deeper level is built, for
  that pair or any other.

Stopping early is always sound: a shallower window is a window.

A level can have no live pair: every word of that depth is quiet, and
the state after `k` bytes does not depend on where the stream was
before them. Such a state needs no search: the stream goes straight to
the last `k - 1` bytes of the chunk.

The live pairs are enough to find the nearest register state. Take a
shortest path from `s` to one, of `d` bytes. If its pair were dropped
at some level `j <= d`, the state after its first `j` bytes would also
be the state after bytes 2 to `j`, and the register state would be
`d - 1` bytes from `s`. So the pair lives to level `d`, where the
construction sees the register state and stops.

`WINDOW_PAIRS`, like `WINDOW_AFTER` and the two selectivity constants
below, is a first guess: nothing has been measured for it yet, and the
step named with each settles it.

### Choosing what to look for

The windows of different depths are different sets, and the search
must be for the one whose depth the stream uses. A word of the window
of depth `j` need not begin any word of the window of depth `j + 1`:
in `fx$|foobar` the window of depth 2 is `fo`, `fx`, and the one of
depth 3 is `foo` alone. Searching for `fo` with a tail of one byte
loses `fx` at the end of the input.

From the levels:

1. For each position `j`, the bytes that some word of the window of
   depth `j + 1` has there.
2. The two positions whose byte counts have the smallest product. Their
   distance is at most 15 (`MAX_PAIR_DISTANCE`). On a tie, which is the
   usual case (every
   position of a literal has one byte, or the two cases of a letter):
   two positions whose byte sets share no byte before two that do, then
   the earlier second position (a shorter tail), then the earlier
   first. A pair of positions with a common byte passes at
   every position of a run of that byte (`//` in `//path` over
   `////…`); Hyperscan's single-literal matcher avoids it the same way
   (see `plans/pair-search-kernels.md`, section 2).
3. The depth used is the second position plus one: the tail stepped at
   the end of a chunk is no longer than the search needs.
4. For those two positions, the exact set of byte pairs of the window
   of that depth, as products of byte sets: for each class at the
   first position, the classes that words of that window through it
   have at the second. (The bytes of step 1 only serve the choice; at
   the first position they can be more than this window has.)

The search:

- one product whose two sets are each a byte, or a byte under a mask
  (the two cases of a letter): `memmask_pair`;
- anything else: `memclass_pair_at` on the products, and
  `memclass_pair` when the two positions are adjacent (the entry with a
  distance costs 13% per call in 64-byte windows). If its table had to
  be widened, the pairs it really takes are the ones counted below.

A `MaskedPair` is 160 bytes, aligned to 32. It is kept with the plan's
scans, one per window, and not in the table's rows.

Windows are searched for on every target, with no `cfg` around the
choice (decided with the user on 2026-12-21). On aarch64 the two
kernels are byte loops for now (`memmask_pair` has no NEON path yet,
`memclass_pair` has none planned), slower than the needles' `memchr`:
that target gets its speed when the NEON paths land, and until then a
window search there can be slower than today's scan.

A window is kept only when it stops less often than the needles, as far
as counting bytes tells (nothing better is known when the table is
built, and the repository has no realistic haystack):

- at most 256 of the 65,536 byte pairs (the cap the pair prefilter
  measurements of 2026-12-15 support), and
- at least 8 times fewer pairs, as a share, than the needles are bytes.

Both numbers are constants to be settled in step 2.

**What gets no window.** A needle that changes the state for good. A
word is quiet when reading it brings the stream back to where it would
be without its first byte; if a needle leads to a state the stream
does not come back from, whatever follows, every word that begins with
it is in the window, and the window is that needle followed by any
byte: 255 or 256 pairs, no rarer than the needle.

`\?[^&]*&admin=` (`query_text`) is made of such needles. A `?` enters
the state that waits for `&` and the stream stays there until one; an `&` that
`admin=` does not follow sends it back to the start. Both windows are
`needle, any byte` and the rule above drops both: every `?` and every
`&` has to be stepped. (Found on 2026-12-22 by running this section's
rule on the dumped tables of the fixtures, before any code:
`target/compare/window-scans/fixture_windows.log` of worktree
`01MADDGTTF8NP6178BGKTZNKH1`; a check by the definition to depth 5
agrees. The first version of this plan named `query_text` as the
fixture of step 3 and expected it faster.)

Windows pay where a needle usually leads back after a few bytes: the
failed start of a literal. A pattern whose needles each move the match
forward needs something else, the inner literals that section 1 leaves
out.

## 3. The stream

A scan state with a window has two searches. Which one runs:

- **The needles first**, as today. Where they are rare this is the
  fastest search there is (`memchr` at 39 GiB/s here, against 23.5 for
  `memmask_pair` and 14.4 for `memclass_pair_at`), and the `_once`
  fixtures must not lose it.
- **The window from the first needle found nearer than `WINDOW_AFTER`
  bytes**, for the rest of the call. First value 256: a stop costs a
  `memchr` restart and a few table steps, about what 300 to 900 bytes
  of the slower search cost.
- **The pause as today** when window hits come close together
  (`SCAN_NEAR`, `SCAN_PAUSE`): an input full of the window's two bytes
  is stepped through.

The choice is a local of the call, like `near`; the stream stays one
state id and its registers.

A window search over `rest = input[i..]`, with depth `k` and tested
positions `o1 < o2 = k - 1`:

1. It needs `rest.len() >= SCAN_MIN`, which is at least `k`.
2. The kernel runs over `rest[o1..]`; a result `q` with `q + k >
   rest.len()` is no hit (claim 2).
3. Hit at `q`: `i += q`, state unchanged, table steps. At least one
   byte is stepped before the next search, as after a needle today.
4. No hit: `i = n - (k - 1)`, state unchanged, table steps to the end.
   Fewer than `SCAN_MIN` bytes are left, so no scan starts in the tail.

A state whose window of depth `k` is empty skips 2 and 3.

Where it goes:

- **Plans with one scan state** (`OnlyScan`; 31 to 40% of the admitted
  corpus plans, and every fixture of the table above but `word_text`):
  the window's search is built into the loop next to the needles', one
  instance per kind of window search.
- **The general loop**: the window is looked up with the needles
  (`needles_of`, cold).

Both loops are sensitive to code placement (section 12 of
`plans/compiled-control.md`, "Scan results" to "One scan state"). The
loops of plans without a window must stay the same machine code.

## 4. Shared scans (part 2)

A shared scan is up to four states that every byte but the needles
keeps the stream among, the state after such a byte being told by the
byte. The window generalises with one more table.

**Restart state.** For each byte `a`, `restart(a)` is one of the states:
for a byte that is not a needle, the state it leads to from any of
them, as today; for a needle, a state of the scan chosen when the table
is built.

**Definition.** With the stream in `restart(a)` after byte `a`, the
word `w` is quiet when the table leads from `restart(a)` over `w` to the
same state as from `restart(first byte of w)` over the rest of `w`.
The window is the set of `(a, w)` that are not quiet: a word and the
byte before it.

**Construction.** As in section 2, with one more component. For each
state `r` that `restart` takes and each class `c`, the first pair is
`(successor(r, c), restart(c))`. It is quiet for a class that is not a
needle, by what a shared scan is. Later levels step both states as
before. A window word is a path together with the `r` it started from;
the search sees `r` only through the byte before the word, which can
be one of the two tested positions.

Claims 1 to 4 hold with "in `s` at `q`" replaced by "in
`restart(byte before q)` at `q`", for any choice of `restart` on the
needles; the proofs do not use how it was chosen. In claim 4, `d` is
the smallest distance to a register state from any state `restart`
takes. A good choice is the
state a needle leads to from a state of the scan it does not leave (in
`\bfoo`, `f` after a word byte keeps the state after a word byte): it
is where the stream is when the needle starts nothing.

What it gives: for `\bfoobar\b` the window is a byte, then `foobar`,
and the two positions chosen are in `foobar`; for `\d+\.\d+` it is
`digit . digit`.

In the stream, the window search of a shared scan starts where a pair
scan starts today, at the byte before a needle that was found, so the
byte before the first word is in the haystack. It may start at `q`
only if the stream is in `restart(input[q - 1])` there. That holds
after a byte that is not a needle; after a needle it has to be tested,
since `restart` of a needle is a choice and the stream may be in
another state of the scan (three states, `restart(a)` the third, input
`aa`: after the first `a` the stream is in the second).

On a hit at `q` the stream goes on from `q` in `restart(input[q - 1])`.
Without a hit it goes on from `n - k + 1` in `restart(input[n - k])`,
not in the state it had.

Open, to be settled by measurement in step 5: whether the window
replaces the pairs of a shared scan when it is the more selective, or
becomes a third search after them. The pairs stay as they are until
then.

## 5. Checks

**Before any code** (2026-12-21). A model of sections 2 to 4 was
written from this text alone by a reviewer who had not seen the
design, and run against stepping every symbol: random and hand-made
tables of 3 to 8 states over 2 to 4 symbols, every table of 3 states
over 2 symbols, random chunks, register states, shared scans. It is in
`target/compare/window-scans/` of worktree `01MAAG8GNPJGJMWZ59SWB70MZS`
(`window_model.py`, `run.log`, `FINDINGS.md`).

- No disagreement in 4.16 million cases, under the readings the
  reviewer chose where the text was ambiguous. Those readings are now
  the text. The rule that picks the two positions was changed after
  the run (smallest product); the model had also passed with any two
  positions, so soundness does not rest on that rule.
- It found what this version corrects: the pairs taken from a deeper
  window than the one used; when a shared window search may start and
  where it goes on without a hit; the register limit read pair by
  pair; the example of the cut word; the proofs of claims 3 and 4,
  which were written for one search.
- It did not cover: bytes, masks and widened class tables (its symbols
  are classes); depths above 6 to 8; register values (only which steps
  touch one); the kernels; the pair scans next to a shared window.
  Section 4 was run on random positions only.

**On every plan built in a test** (`check_scans`, extended), with its
own code, not the construction's:

- every word that the search of a window lets pass is quiet, for words
  of the depth the stream uses (the second position plus one), not of
  the depth that was built: checked on the deepest level, the check
  passes a search for `fo` in `fx$|foobar`. It follows the pairs of
  states again from the search's own membership test, a class at a
  time;
- no state within `k - 1` bytes of the scan state is a register state,
  and no scan state is one;
- the depth and distance are within their limits.

That check is one-sided: it accepts a search that stops too often. The
other side is a test of the construction: on plans small enough, the
levels are compared with the definition computed word by word
(`after(w)` against `after(w without its first byte)`), and must be
equal.

**Streams against the NFA and against stepping**, whole and in chunks
of 1, 17, 1,500 and 16 KiB, unrolled and with counters kept:

- `window_scans_agree`: fillers made of pieces of the window (`fo`,
  `foob`, `oobar`), a match at the start, in the middle, across a chunk
  boundary, at the end, or none. Each run long enough to scan checks
  that window searches ran (a thread-local count, as `PAIR_SCANS`).
- `window_scans_rebuild_the_state`: the cases where the state after a
  skip decides the answer:
  - a match that ends inside the tail of a chunk, and one that needs
    the end of the input there (`fx$|foobar` on `fx`);
  - a cut word whose first tested byte fits (`ac$|cbd`, chunk `zac`
    then the end);
  - a first tested position that is not the first byte (`[fg]oobar`,
    positions 1 and 3);
  - a window as deep as its first register state (a pattern whose
    chosen second position is the last byte before the gap, as
    `[fg][op]x.{0,100}bar`);
  - a window that overlaps itself (`abab` over `ababab…`);
  - a hit whose first bytes are the end of an earlier partial match;
  - a window cut by the end of a chunk, with the rest in the next;
  - `foo.{0,100}bar` with a second `foo` inside the gap.
- The tests can force the two positions of a window. The rule of
  section 2 gives positions 0 and 1 or 0 and 2 to most patterns, and
  three of the wrong versions below are then the same code as the
  right one.
- Wrong versions the tests must catch, listed in the results as for the
  pair scans: a tail of `k - 2` bytes; a cut word taken for a hit; the
  stream resumed at `p + 1`; the kernel started at `rest[0]`; a window
  deeper than the first register state; a live pair dropped; the pairs
  of a deeper window than the one used. A quiet pair kept is not among
  them: it only makes the search stop more often, no stream test can
  see it, and the two-sided test of the construction above is what
  catches it.

**A generator of its own.** `rethoc fuzz --compiled-control` barely
reaches scan code (inputs under about 128 bytes, a scan needs 16
ahead, and the window search starts after a near needle). An ignored
proptest: patterns of a few literals, classes and `\b` over three or
four bytes, inputs of 16 to 600 of the same bytes, chunked at random,
against the NFA.

## 6. Performance evidence

The fixtures compared with `regex-automata` are those of the
`regex_automata` bench (PR #73, merged 2026-12-21; it was called
`compiled_control_automata` before it landed), which shares its cases
with `compiled_control` through `benches/common/engine_cases.rs`.

Method: `scripts/perf.py wall` against `main`, both builds pinned and
alternated, with the alignment `.cargo/config.toml` pins;
`bench-mode status` noted. Short fixtures on rotating windows, not one
input repeated. 1-byte chunks are reported, not weighed.

New fixtures in `compiled_control`:

- a needle every 256, 1,024 and 4,096 bytes with no window word (where
  `WINDOW_AFTER` decides);
- the window's two bytes at every other position (`fofo…`), the floor;
- `foo.*bar`, the fixture of step 3: two scan states of their own,
  with the windows `fo` and `ba` (`.` takes `\n` too, so the second
  state is only left by a match). Over text without `foo`, where the
  first state's window runs in the general loop, and over text after
  one `foo`, where the second's does.

Acceptance (the floors were agreed with the user on 2026-12-21; they
decide whether a step merges, not whether the work is finished):

1. `control_tier1_literal_text`, `gap_text`, `tier3_gaps_text`: at
   least 2.5 times today in 16 KiB chunks, and faster at 1,500 bytes.
2. `literal_dense`, `tier2_dense_candidates`, `tier3_dense_candidates`,
   `tier3_candidate_run`: at least 10 times today.
3. `tier3_rule_text`: at least `regex-automata` meta (3.5 GB/s).
4. Fixtures whose needles are rare (`*_once`, `literal_sparse`,
   `aws_key_text`): within 3%.
5. `lines_132` (step 2), `foo.*bar` on its two inputs (step 3, two
   scan states of their own), `word_text` and `word_gap_text` (step 5,
   shared scans): faster than today. No factor is set: today's figures
   for them on `main` are taken when the step starts. `query_text` is
   the control of step 3: two scan states of their own and no window
   (section 2), so the general loop with windows compiled in must
   leave it within noise.
6. Every other `compiled_control` fixture within noise; the loops of
   plans without a window are the same machine code
   (`scripts/perf.py asm`).
7. Build time of the admitted CRS, ET Open and Snort plans: at most 3%
   above `main`. The work of the windows is measured on its own in
   step 1.

### Against `regex-automata`

A floor can be met well below `regex-automata`. Every result below it
is explained, whether or not a fix is known (required by the user on
2026-12-21): the explanations are what the next improvements start
from.

Each step that changes the stream (2, 3 and 5) reports the `compiled`
and `ra_meta` rows of the `regex_automata` bench for every fixture
whose plan has a window: whole (`vs_automata`, `vs_automata_counted`)
and in 64- and 1,500-byte windows (`vs_automata_short`). For each row
where `compiled` is the slower, the results record:

- what each side searches for there: our two positions and kernel, and
  the prefilter `regex-automata` chose (read from its debug log or its
  source, not assumed);
- the ceiling: our kernel alone over the same input with the same
  pair, as in `pair_search`;
- where the rest goes, counted, not estimated: stops of each search
  (needles, window, pauses), bytes stepped by the table against bytes
  skipped, tails at chunk ends;
- the cause, as one of: a slower kernel for the same search; a less
  selective search (two bytes against a whole literal or a set); the
  cost of a stop; the tail of a chunk; the trigger; the input given
  (`ra_meta` gets a whole haystack and keeps no state between calls);
  or not understood.

"Not understood" is a valid entry only with what was measured and
ruled out, and it is carried into the open questions.

Fixtures of that bench whose plan has no window get one line saying
why (`keywords_text`: no scan state, which is the second open question
of section 8; `query_text`: needles that change the state for good,
section 2). Where `ra_meta` is the faster on one of them, the line
also says what it searches for there.

The numbers of 1 to 3 are floors, not estimates. On the text of
`control_tier1_literal_text` the kernels alone run at (GiB/s, from
`plans/pair-search-kernels.md`):

| | no hit, 1 MiB | 1500-byte windows | 64-byte windows |
|---|---|---|---|
| `memmask_pair`, exact | 23.5 | 17.8 | 7.6 |
| `memmask_pair`, either case | 23.5 | 15.4 | 6.9 |
| `memclass_pair_at`, distance 3 | 14.4 | 10.6 | 4.8 |

How much of that the loop keeps is what the steps measure.

The Callgrind gate does not reach compiled control; it is run once
before the last step is pushed.

## 7. Steps

Each is one pull request, with the tests, clippy and `cargo fmt
--check` passing.

1. **Windows built, not used.** The construction of section 2 for
   scans of their own, its limits, the extended `check_scans`, the
   windows in `dump --compiled-control` and `info`. A report over the
   three corpora: scan states with a window, its depth, the pairs it
   takes against the needles, the build time. Settles `WINDOW_PAIRS`.
   Needs no kernel.
2. **Plans with one scan state.** The search choice, the two searches
   and `WINDOW_AFTER` in the `OnlyScan` loops, with register states and
   without; `window_scans_agree`, `window_scans_rebuild_the_state`, the
   generator. Needs `memmask_pair` and `memclass_pair_at`. Acceptance 1
   to 7 and the comparison with `regex-automata`; settles the two
   selectivity constants and `WINDOW_AFTER`.
3. **The general loop.** Windows of scans of their own in plans with
   several scan states. `foo.*bar` is the fixture and `query_text` the
   control; the comparison with `regex-automata` again.
4. **Shared scans: windows built, not used.** `restart`, the
   construction and the check of section 4, the report again.
5. **Shared scans in the stream.** The window beside or in place of
   the pairs, by measurement; `word_text` and `word_gap_text` are the
   fixtures. The comparison with `regex-automata` again.
6. **Record.** Results in section 12 of `plans/compiled-control.md`,
   with the table of what is still below `regex-automata` and why;
   section 8 and the module docs of `compiled.rs` brought up to date.

No step waits for a kernel any more: both are on `main` (PR #75).

## 8. Open questions

- **The trigger.** "Needles until one is near, then the window for the
  rest of the call" is the starting point (agreed with the user on
  2026-12-21; the measurements of step 2 say where to go from it). It
  is the simplest rule that keeps `memchr` where it wins. Always the
  window, where it exists, is simpler still; from the kernels' speeds
  alone (39 GiB/s against 23.5) it would cost the `_once` fixtures
  about 40%, which is an estimate. Step 2 measures both.
- **Windows for states without a scan.** A state that too many bytes
  leave has no needles, but its window can be rare.
- **Depth against the tail.** A deeper second position can be rarer
  and costs a longer tail at each chunk end; with 64-byte chunks that
  is a visible share. The choice of section 2 takes the rarest two
  positions first and the shorter tail only on a tie; step 2 says
  whether the tail should weigh in more. The kernels
  already show the cost: in 64-byte windows `memclass_pair_at` does 5.5
  GiB/s at distance 1 and 4.8 at distance 3.
- **The kernel's test of the last positions.** The kernels report a
  first byte in the last `distance` positions of their haystack. Claim
  2 makes this stream discard those results and step the tail anyway,
  so it pays for a test it does not use: about 11 points of the 64-byte
  figure for `memmask_pair`. An entry without that test is a kernel
  follow-up if step 2 shows it in short chunks.
- **aarch64.** Windows are searched for there with byte loops until
  the NEON paths exist (section 2); that is step 3 of the kernel plan,
  still open, and `memclass_pair` has no NEON path planned at all.
