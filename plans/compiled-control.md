# Compiled control for the grouped NFA

Status: C1 to C5 implemented (section 10), C6 open. Written 2026-12-12 against `5567cf6`,
revised the same day after reading the literature (section 14) and after
checking the soundness claims (section 15). An
experiment plan, not an automatic-selection change. It follows
[the grouped plan](grouped-nfa.md) and reuses the conventions of
[the sparse counting experiment](sparse-counting-sets.md): a separately
forceable variant, checked against the NFA, measured before any decision.

"Compiled control" is a working name.

## 1. Decision and experiment question

Build a separately forceable execution variant of the grouped NFA in which
the *control* is a table built completely at compile time, and a stream
holds only a **match state**: a control-state id and, for counted scopes,
count registers. No cache, no eviction, no worker scratch, nothing learned
while matching.

Do not add a numbered tier, change Tier 1 or Tier 2, or change default
dispatch during the experiment.

Decided on 2026-12-12: this variant is to be built although
[the engine directions](../docs/research/counting-engine-directions.md)
rank a deterministic control after other work ("a new deterministic tier
is not a prerequisite") and warn that general determinisation is unsafe
for untrusted patterns. The limits of section 7 are the answer to the
warning.

Question: for which patterns can the control be built within compile-time
limits, and is matching from the table at least as fast as the engine
selected today (warm Tier 1, Tier 2, the grouped NFA), once compile time,
table size and per-stream memory are counted?

Why it may be worth it:

- **Many streams of many patterns.** Per-stream state is a few bytes and
  fixed by the pattern; there is no `MatcherMemory` to size, share or warm.
- **No cache regime.** Nothing to evict, so no behaviour that depends on
  `RETHOC_DFA_STATES`, and invariant 4 holds by construction.
- **Per-state acceleration.** A state known at compile time can carry a
  cheaper way to consume bytes (section 8).

## 2. What it is

Without counters it is the subset construction over the grouped plan,
followed by minimisation: the minimal DFA of the pattern for unanchored
search with a sticky match. Tier 1 builds the same sets lazily into a cache
and does not minimise.

With counters it is the subset construction on the control part only. A
control state is the set of live rows; the contents of the counted rows
stay as data in the stream. A transition is a fixed list of register
operations and a next state that may depend on tests of the registers.

In the literature this is an XFA (a DFA with scratch memory and update
instructions) whose data is never determinised, and a counting-set
automaton whose sets are kept per state instead of per counter. Section 14
gives the sources; sections 5 to 8 say which of their techniques are
adopted.

## 3. Evidence so far (probe C0)

A throwaway probe enumerated the reachable live-row sets of every unique
CRS pattern (303), each compiled with default unrolling and with every
repetition as a counter, compile limit lifted. Counter-free plans were
minimised; plans with counters were not, and their counts are upper bounds
(every continue/break outcome the bounds allow is followed).

Taking the better compilation per pattern:

| Control states | Patterns |
|---|---|
| at most 256 | 241 |
| 257 to 4,096 | 38 |
| 4,097 to 65,536 | 5 |
| 65,537 to 1,000,000 | 7 |
| still growing at 1,000,000 | 4 |
| not explored (grouped analysis: too many states) | 8 |

For the 284 that fit a `u16`: table size (states × byte classes × 2 bytes)
median about 1 KB, 90th percentile 35 KB, largest 3.4 MB; 247 need no
registers, the others a median of 64 bytes and at most 704.

Observations that shape the plan:

- **Minimisation is required.** `(?:ASIA|AKIA|AROA|AIDA)[A-Z0-7]{16}`
  unrolled has 5,472 raw sets and 24 minimal states.
- **Raw can exceed a limit the minimal table meets.** Rule 941170: 112,781
  raw, 5,970 minimal. Four patterns fit a `u16` only after minimisation.
- **Registers shrink control.** Rule 951240: 32,177 minimal states
  unrolled, 2,524 with two counters and 32 bytes of registers.
- **Cost concentrates in rejected patterns.** With a 65,536 cap the median
  exploration is under 1 ms and 248 patterns take under 10 ms; the 15 that
  hit the cap take 2 to 6 s each. Minimisation is negligible.

The probe, its results and a summary script are in
`target/compare/control-states/` (untracked); the probe source is not
committed.

## 4. Scope

Admitted: what the grouped analysis admits (`analysis.rs`: flat scopes,
acyclic zero-width graph, reviewed assertions, row budget), and whose
control fits the limits of section 7. Counted bodies of several states are
in scope, since registers are kept per state as in the exact engine.

Out of scope for the experiment:

- nested counters and zero-width cycles (rejected by the shared analysis);
- automatic selection;
- a canonical minimal form for control states with registers (none exists,
  section 14); only the safe merge of section 6 is done;
- decomposing a pattern into literals and smaller automata before building;
- sharing a table between patterns (multi-pattern scanning).

## 5. Definitions

All of these are computed from the grouped plan (`GroupedNfaPlan`) and
nothing else, so that the table is a function of the engine it stands for.

**Raw node.** A node that can hold a row after a byte is consumed: the
target of a consuming edge.

**Previous-byte class.** Two bytes are in one class when no assertion of
the plan tells them apart as the previous byte, whatever follows: any next
byte, an unknown next byte (end of a chunk), or the end of input. Class 0
is the start of input. A plan without assertions has one class.

**Byte class.** Two bytes are in one class when every consuming node
accepts both or neither with the same targets, every assertion evaluates
alike with each as the next byte after every previous-byte class, and both
are in the same previous-byte class.

**Control state.** A pair (L, p): the set L of live raw nodes and the
previous-byte class p. Two more states are distinguished: `MATCH`, entered
when a closure reaches `Match` and never left, and `DEAD` (section 6,
step 4).

**Step.** From (L, p) on a byte of class c: seed the start node, apply the
zero-width transfers of the live nodes in the plan's topological order
with assertions evaluated for (p, c), go to `MATCH` if `Match` is reached,
otherwise let every live consumer that accepts c move its row; the result
is (L', class of the byte as a previous byte). This is `close` followed by
`consume` in `exact.rs`, on sets of nodes instead of rows.

**Register.** The row of a raw node inside a counted scope. Rows of nodes
outside any scope hold one bit, which is membership in L, and are not
stored.

**Operations.** What a step does to registers, in execution order:
`Seed(r)` (insert count 0), `Move(r, r')` and `Union(r, r')` (transfers
between rows of one scope), `Shift(r, r', min, max)` (the increment, as
`increment` in `exact.rs`), `Clear(r)`.

**Outcome.** A `Shift` of a nonempty row reports two bits: *continues*
(some incremented count stays below `max`, or the counter is unbounded)
and *breaks* (some incremented count is at least `min`). Both are tests on
the extremes of the row, as the guards of a counting-set automaton are.
The combinations that can occur are fixed by the bounds:

| Bounds | continues only | breaks only | both |
|---|---|---|---|
| `{min,max}`, `max = 1` | no | yes | no |
| `{min,max}`, `min <= 1 < max` | no | yes | yes |
| `{min,max}`, `2 <= min` | yes | yes | yes |
| `{min,}`, `min <= 1` | no | no | yes |
| `{min,}`, `2 <= min` | yes | no | yes |

**Transition.** For (state, byte class), in two phases, because what a
step does after an increment depends on its outcome (a break seeds the
next counter, a continue keeps the body live):

1. the `Shift`s of the live increment rows, which report their outcome
   bits;
2. for each outcome combination that the table above allows, an operation
   list for the rest of the step and the next state.

A transition without `Shift` has one list and one next state. Phase 1 does
not depend on phase 2: the input of a `Shift` is a union of raw rows of
its scope. A `Seed` or another `Shift`'s result can reach an increment by
zero-width steps only through a body that matches the empty string, which
the shared analysis rejects as a zero-width cycle. The build checks this
on every transition and rejects the variant if it ever fails.

The operations of one step are a simultaneous assignment (new rows from
old rows). Executing them needs a temporary of at most the stream's
register words, on the stack.

**End flags.** *final*: the closure at end of input reaches `Match`.
*certain*: the closure with the next byte unknown reaches `Match`; it is
needed only to report a match between chunks as early as the exact stream
does, not for the answer of `finish`. In a state with live increment rows
both depend on the registers, so they are stored per outcome combination
like a next state, and `finish` evaluates the `Shift` tests without
changing the registers. They stand for the exact stream's provisional
closures.

Without registers (C1) *certain* is not a flag: a raw state that is
certain is replaced by the one absorbing `MATCH` state when it is first
reached. A pass with the next byte unknown holds before every byte and at
the end of the input (checked for every assertion kind), so nothing that
follows could change the answer. Minimisation may merge further states
into `MATCH` (final, and every byte leads to `MATCH`); the stream then
reports a match earlier than the exact stream, never a different one.

## 6. Construction

Seven steps. Every loop is bounded by a limit of section 7; exceeding one
rejects the variant and nothing else.

1. **Classes.** Compute the previous-byte and byte classes of section 5
   once from the plan.

2. **Exploration with early stop.** Breadth-first from (empty, 0), sets
   interned in one arena by a hash of their words. Stop and reject on the
   first state past the raw cap: nearly all construction time goes to
   patterns that end up rejected (section 3), so the cap is the bound on
   wasted compile time. At most cap × byte classes steps, each over at most
   the plan's nodes.

3. **Outcomes.** A step whose closure applies `Shift` to k live rows
   produces one successor per allowed combination, at most 3^k. Only the
   combinations of the table in section 5 are generated, and a `Shift`
   whose source row is not live generates none. Reject above the outcome
   limit. This follows the counting-set construction, which builds guards
   only from the transitions actually taken and drops unsatisfiable ones.

   As built (C4, `compiled/counted.rs`): the step is run on symbols. A
   register's next value is a union of *terms*: a register of the state
   before, a seed, or what an increment lets continue. An increment takes
   the union of the registers that reach it and reports whether a count
   continues and whether one breaks; the allowed reports follow from its
   bounds alone (one to three), and the combinations of a step are
   enumerated as a mixed-radix number. Combinations that lead to the same
   set with the same assignments are one entry. The construction requires
   that no increment of a step takes a seed or another increment's result
   (the increments of a step are then independent, and run in any order);
   a plan that breaks this is rejected (`DependentIncrement`). None of
   the 86 counted CRS plans does.

4. **Dead states.** One backward pass from `MATCH` and from the *final*
   states marks every state from which no match can follow; they become
   the single state `DEAD`. For an unanchored pattern none exist, since the
   start is reseeded at every byte; for an anchored one the stream can stop
   reading, as it does after a match.

5. **Subsumption (optional, C1b).** Prune each set before interning it.
   Call a raw node *eligible* when it is outside every counted scope and
   its zero-width closure reaches no increment and no assertion. Let S be
   the greatest relation on raw nodes that contains every pair (q, q),
   relates two different nodes only if both are eligible, and for which
   (q, p) in S with q different from p implies:
   - if the closure of q reaches `Match`, so does the closure of p;
   - for every byte class c and every raw successor q' of q on c, the
     closure of p reaches `Match` or p has a raw successor p' on c with
     (q', p') in S.

   S is computed by refinement from all pairs. From a set L, drop q when
   some other p in L has (q, p) in S, keeping the lower-numbered node of
   two that simulate each other. Since p then matches, no later, on every
   continuation on which q matches, and a match is sticky, the set's
   answers are unchanged (argument and check in section 15). In the AWS
   pattern a count node simulates every earlier count node and every
   prefix node: 5,471 raw states become 27, against 23 minimal. On CRS it
   halves the raw states and recovers the four patterns that a 65,536 cap
   rejects although their minimal table fits, but only one of them under a
   16,384 cap. No paper read does this on NFA states; the derivative
   engines do the equivalent on regex terms.

   As built (C1b, `Sim` in `compiled.rs`): the start node counts as a
   member of every set, since every closure starts from it. The relation
   is refined from a worklist, a node being looked at again when a
   successor of it lost a cover, successors first; its work has a budget
   of its own, above which the sets are explored unpruned (the build is
   not rejected, and the work of a relation given up is not counted
   against the exploration). Pruned sets depend on the path that leads to
   them, so a pattern can now and then explore a few more sets with
   pruning than without. Results in section 12.

6. **Minimisation.** Without registers: Hopcroft's algorithm on the
   explored automaton, initial partition by the end flags; the result is
   the minimal DFA. With registers: the same refinement, but two states
   may share a block only if, for every byte class, their operation lists
   are identical and their outcome combinations lead to the same blocks.
   That merge is safe and is not a minimal form.

   As built (C4): the same Hopcroft pass as without registers, over
   padded letters: the byte classes, then two *probes*, which ask with
   the registers at hand whether the state is final and whether its match
   is certain. The initial partition is by operation list per letter.
   Before it, the states from which `MATCH` cannot be reached under any
   combination become `DEAD`.

7. **Table.** Counter-free: `next[state][byte class]`, a `u16`. With
   registers: the entry names an action (operation list, and next state
   indexed by the outcome bits). States are numbered so that a comparison
   tells `MATCH`, `DEAD`, accelerated states (section 8) and the rest
   apart.

The variant uses the regex's own compilation, once. Which unrolling suits
it is open question 4.

## 7. Compile-time limits (invariant 2)

Deterministic limits, not time:

| Limit | Default to start with | Basis |
|---|---|---|
| Raw control states explored | 16,384 | CRS curve below; Hyperscan's DFA threshold is the same value |
| Raw table entries (raw states × byte classes) | 2^21 | Bounds the construction's transient memory, about 16 bytes an entry at the peak of minimisation (raw table, its inverse and offsets), beside the explored sets; never the binding limit on CRS |
| Exploration work (nodes closed, consumers fired, words scanned; with counted scopes also 48 a combination, plus its set and code) | 2^25 | Bounds build time: 0.2 to 0.4 s when reached. Counter-free, 12 times the largest admitted CRS build; with counters it is the binding limit for 3 to 6 CRS patterns |
| Final control states | 65,535 (`u16` id) | |
| Table bytes | 4 MiB | states × classes × entry size, plus actions |
| Outcome combinations per transition | 81 (four live increments) | Reached by two CRS patterns, passed by none; at most five increments in a step |
| Work of the simulation relation | 2^24 | Above it the relation is given up (no pruning, and nothing taken from the exploration work); within it, it counts in the exploration work. No CRS pattern needs 2^19; `foo.{0,1000}bar` unrolled needs 16.1 M, nearly all of it |
| Register words per stream | 128 (1 KiB) | Also the size of the step's temporary; CRS needs at most 69 |

Admission on CRS by raw cap, default unrolling (303 patterns):

| Raw cap | Admitted | Rejected although the minimal table fits |
|---|---|---|
| 1,024 | 252 | 15 |
| 4,096 | 267 | 9 |
| 16,384 | 279 | 2 |
| 65,536 | 280 | 4 |
| 262,144 | 286 | 0 |

16,384 admits all but one of what 65,536 does at about a quarter of the
worst-case work. The third column is what step 5 could recover. C1 reports
admission and build time as functions of each limit and confirms or moves
the defaults.

**C1 measurement** (`crs_report`, release, counter-free plans only, 285 of
the 303 patterns compile). Default unrolling:

| Raw cap | Admitted | Rejected: counted scopes | Rejected: raw states or work | States p50 / p90 / max | Table bytes p50 / p90 / max / all | Build, admitted | Build, rejected |
|---|---|---|---|---|---|---|---|
| 1,024 | 239 | 18 | 28 | 25 / 165 / 695 | 840 / 9,900 / 48,650 / 0.85 MB | 0.08 s | 0.07 s |
| 4,096 | 252 | 18 | 15 | 28 / 249 / 2,764 | 918 / 13,720 / 221,120 / 1.56 MB | 0.18 s | 0.15 s |
| 16,384 | 259 | 18 | 8 | 30 / 322 / 5,201 | 972 / 23,088 / 416,080 / 2.52 MB | 0.31 s | 0.45 s |
| 65,536 | 259 | 18 | 8 | same | same | 0.31 s | 1.59 s |

The times are totals over the corpus; the slowest single build at the
default cap is 74 ms, a rejection. 227 admitted tables have at most 256
states. Raising the cap to 65,536 admits nothing more and more than
triples the cost of the rejections: 16,384 stays. No pattern is rejected
by the entry, final state or table limits. With unrolling off, 233 are
admitted at 16,384 (46 wait for counted scopes, C4). The 18 counted
patterns of the default compilation are the difference from the probe's
279.

The table bytes above are C1's (`u16` entries, rows of exactly the
byte classes). Since C3 the entries are `u32` and rows are padded to a
power of two: 7.49 MB for the corpus at the default cap (section 12).

The raw state and entry limits do not bound time by themselves: a step
costs up to the plan's node count. A pattern of 360 branches that stay
live on every byte, under states that depend on the last two bytes, was
admitted after 6.4 s (review of C1). The work limit counts the nodes a
closure visits, the consumers that fire and the bitmap words scanned; the
largest admitted CRS build does 2.7 million, the limit is 2^25, and the
6.4 s pattern is now rejected in about 0.2 s
(`long_steps_are_rejected_by_the_work_limit`).

## 8. Runtime

```text
Stream  { id: u16, registers: [u64; R] }      R fixed by the pattern, 0 without counters
chunk   for each byte: entry = next[id][class[byte]]
        counter-free: id = entry
        otherwise:    run the action's Shifts, collect their outcome bits,
                      run the operation list of that combination,
                      id = its next state
        stop at MATCH or DEAD
finish  final[id], or final[id][outcome bits] with live increment rows
```

The previous byte is in the control state, so the stream stores no `prev`,
`at_start` or `matched`.

As built (C4): the stream is 32 bytes (the id and a boxed slice of
register words, empty without counters) plus 8 bytes a register word.
States with registers have the highest ids; the loop of the counter-free
states is unchanged and leaves to a separate one when it meets such an
id. Whether a match is certain depends on the registers in those states:
it is asked at the end of each chunk, not at each byte, so `ismatch()`
is exact between chunks and the stream may read a little further than
the first certain byte within one. `finish` asks the final probe.

### Register representations

Chosen per counted scope at compile time. C4 implements the first; the
others are C5 and each must be shown equal to the first.

| Representation | When it is exact | Source |
|---|---|---|
| Bitset row, shift and mask | always (the exact engine's rows) | `exact.rs` |
| Largest count only (one integer) | the counter is `{min,}`; or it is finite and the node its break leads to reaches `Match` through splits alone: no consumed byte, no assertion, no other counter | this plan; section 15, claim 1 |
| The single count (one integer) | in no explored transition does a row of the scope receive from two live sources (a raw row, a `Seed`, a `Move`, a `Union` or a `Shift` result each count as one) | this plan, after counter-unambiguity (PLDI 2022), whose exact analysis is NP-hard and is not used; section 15, claim 2 |
| Circular bitset with the smallest count at or above `min` | always; constant-time shift and range test for wide rows | bit-vector automata, OOPSLA 2023 |

As built (C5, `relayout` in `compiled/counted.rs`), the choice is made
per counter after the exploration, which does not depend on it: the
count kept says what every increment reports, so the control is the same
and only the registers and the code of the actions move.

| Kept | When | In CRS-like terms |
|---|---|---|
| The smallest count | finite with `min <= 1`: every incremented count breaks, and the smallest continues the longest (claim 4) | gaps, `.{0,n}` |
| The largest count | `{min,}` (claim 1) | `x{n,}` |
| The one count | finite, and no register or increment of the scope has two sources in any explored transition (claim 2) | `#[0-9a-f]{6};` |
| The largest count | finite, and every explored closure in which a count of the scope breaks reaches `Match` (claim 1, checked on the explored automaton instead of on the plan) | a count that ends the pattern |
| A row, a bit a count | otherwise | `x[xa]{3}y`, `foo.{10,100}bar` |

A register of one count is one word (the count plus one, 0 for none).
The circular row was not built: see the C5 results.

The AWS pattern is the second row (its break is the match); `#[0-9a-f]{6};`
is the third (a new `#` kills the old attempt). `x[xa]{3}y` and `x[xa]{3}$`
are neither: a byte or an assertion stands between the break and the
match, and two counts are needed.

### Accelerated states

Added only where C3 or C5 measurements justify them.

- **Scan.** A state s whose transition is s itself, with no operation, on
  every byte class except a set E, where the bytes of E fit an existing
  search: at most three bytes (`memchr`), at most eight (`memclass`), or a
  range of at most 64 values (`memrange`). The stream searches for the
  next byte of E. States whose E is larger are not accelerated; the
  derivative engines report that vectorised search loses there. First
  version: only states of plans with one previous-byte class.

  As built (after C5): a scan may be *shared*. A state that is not kept
  by all bytes but a few may still be one of up to four states such
  that every byte outside E leads from each of them to the same one of
  them. A stream in any of them stays among them until a byte of E, and
  the one it is in after a byte is the successor of any of them by that
  byte: the stream searches for E, then takes one table step on the
  last byte passed. The states tried are the state and its successors
  by the most bytes, one more at a time, each of which a byte outside
  E must lead to. This is what states that
  differ in the previous-byte class look like (`\bfoo` before its `f`:
  one state after a word byte, one after another), and it is defined on
  the table, so it also covers a state and the one it falls back to
  (`\d+\.\d+`: after a digit, search for `.`; the start state alone
  searches for ten digits).

  A shared scan is not always the better one: in `foo` the state after
  `f` could search for `o` with the start state, and would stop at
  every `o` of a text. It is left out when a state it is shared with
  has a scan of its own for no more bytes, or a shared one for a proper
  subset of its bytes. The number of bytes stands for how often a
  search stops; nothing better is known when the table is built.

  Then *pairs*: a byte of E does not always leave the states that
  share a scan (`.` after a letter in `\d+\.\d+`: the start state keeps
  it; `f` after a word byte in `\bfoo`). Before a byte outside E the
  stream is in the state that byte leads to from any of them, so
  whether a byte of E leaves them is told by the byte before it, unless
  that one is in E too. The pairs P of a shared scan are E × E and, for
  each b of E, the bytes p outside E such that b leads out of the
  states from p's state, followed by b. When the search stops at b and
  the pair that b ends is not in P, the stream searches on for a pair
  of P, from the byte before b: `memrange_pair` when P is a range
  followed by a range but for at most two bytes in each (`\d+\.\d+`:
  `.` to `9`, then `.`), `memclass_pair` otherwise (Hyperscan's double
  shufti). A superset of P only stops the search more often. At a pair
  whose first byte is outside E, the stream goes on from that byte in
  the scan state (any of the states leads where it does on it); at one
  whose first byte is in E, from that byte too, in the state the byte
  before leads to: that one is outside E, or the pair of the two would
  have been found first. The search for E comes first because it is
  the faster where its bytes are rare (on this machine, 39 GiB/s for
  `memchr` against 21 for `memrange_pair` and 13 for `memclass_pair`
  over 1 MiB with no stop); the pairs take over after a stop that does
  not leave the states.

  A plan with one scan state, not shared, runs a loop of its own for
  each kind of search, with register states or without, with the
  search built in as Tier 1 builds in its prefilter's: no needles to
  look up, no dispatch on their kind (section 12, "One scan state").
- **Run.** A state whose only live register is the row r of a one-node
  body, and a set X of byte classes on which the transition is the single
  operation `Shift(r, r)` returning to the same state when the outcome is
  "continues only". Let k be the length of the stretch of X bytes ahead
  and m the largest count in r; the stream shifts r by
  `min(k, min - 1 - m)` at once and then steps normally. Requires
  `min >= 2`. Not in the literature read.

As built (C5): `Run` is wider than above. A register state has a run
when the bytes of some classes all run one action that has a single
increment, of one register, and that, while the increment reports the
same thing, keeps the state and gives the register what continues. The
stream looks for the next byte outside those classes (the scan states'
searches, or, when the bytes that count are a range or at most eight
bytes, the search for the first byte outside them: `memrange_inv`,
`memclass_inv`; no run when neither applies), no further than
the count allows, and adds the distance to the count. It does so for a
count below `min` (the plan's case), for a count from `min` on (the
inside of a gap), and for a row (shifted by the distance, bounded so
that its smallest and largest counts keep the reports the same). A run
is tried after a byte that kept the state.

## 9. Proposed code and API boundaries

Names describe new work, not existing APIs:

- `grouped_nfa/compiled.rs`: `CompiledPlan` (tables, flags, actions),
  construction and minimisation, `CompiledStream`, rejection type. Split
  if it grows.
- `grouped_nfa/analysis.rs`: reuse `structure`; no change expected.
- `RegexBuilder::build`: opt-in analysis on the final graph,
  `RegexConfig::compiled_control: bool`, default false, stored beside the
  sparse analysis so that a regex compiled without it does not grow.
  Rejection never fails compilation.
- Forcing: `MatcherMemory::matcher_compiled()` for API symmetry (it uses no
  memory) and a standalone `CompiledStream`.
- CLI and checkers: `--compiled-control`, exclusive with `--tier`,
  `--grouped-nfa`, `--sparse-counting`; in `match`, `grep`, `info`, `dump`,
  `brute`, `fuzz`, `shrink`, `sweep`. Forced rejection is explicit.
- `info.rs`, `dump.rs`, `Display`: admission or rejection reason, raw and
  final state counts, byte classes, table bytes, register words and
  representation per scope, accelerated states. `--debug` prints the state
  id and registers after each chunk.

## 10. Milestones

| Stage | Deliverable | Exit gate |
|---|---|---|
| C0 | Probe and CRS numbers (done, section 3) | Limits and staging chosen |
| C1 | Counter-free plans: steps 1, 2, 4, 6, 7; stream; assertions; end flags; forced only (done: `grouped_nfa/compiled.rs`, section 7) | Agrees with the NFA on everything admitted, whole and byte by byte; CRS report of admission, sizes and build time against each limit |
| C1b | Step 5 (subsumption) (done after C3: `Sim` in `compiled.rs`, results below section 12's criteria) | Pruned and unpruned builds give the same minimal table on every test pattern both can build |
| C2 | Tooling: CLI flag, checkers, proptests, fuzz targets, `info`/`dump` (done: `--compiled-control`, backend `compiled`, a CI fuzz step) | Sweeps and a `fuzz --batch` range clean with the backend listed |
| C3 | Timing of C1 against Tier 1 (cold and warm) and the grouped NFA; `Scan` if it pays (done: `benches/compiled_control.rs`, results below section 12's criteria) | Decision criteria of section 12 |
| C4 | Counted scopes: bitset registers, actions, outcomes (step 3), safe merge (done: `compiled/counted.rs`, results below section 12's criteria) | Agrees with the NFA and with the exact rows at every byte |
| C5 | One-integer registers, `Run`, circular rows, each where measured to pay (done: registers of one count and runs; circular rows measured not to pay; results below section 12's criteria) | Each agrees with the C4 registers; timing against Tier 2 and grouped |
| C6 | Report: coverage, compile cost, table and stream memory, throughput; adoption decision | Any selection change is a separate patch |

C1 to C3 stand on their own: a counter-free result is useful even if the
counted part is dropped.

**Order.** C1b was deferred: C2 and C3 came first, and C1b before C4.
Why it could wait, and why not past C4:

- It changes which raw sets exist, never the final table. In the code it
  is one filter on a candidate set before `RawRows::row` interns it, with
  the relation computed once per pattern; minimisation, the table, the
  stream and the wiring do not see it.
- The relation and the pruning are written and checked in the model
  (`Sim`, `prune` in `compiled_control_tests.rs`). C1b ports them onto
  `Explorer` and replaces the model's check by "the pruned and the
  unpruned build give the same table". The model's pruning is written for
  checking; the port stores the relation as a bitmap per node, so that
  pruning a set is a few word operations per live node.
- Measured need at the default cap is small. Of the 8 CRS patterns C1
  rejects for raw states, the probe (section 7) bounds what pruning could
  recover at about 2; raising the cap to 65,536 admits none of them.
  Build time is 0.76 s for the corpus. Neither figure has been measured
  with pruning on the real construction.
- The work limit (2^25) was sized on unpruned builds. Pruning adds work
  per set and removes sets: C1b re-runs `crs_report` and confirms or
  moves it.
- With counted scopes a raw state carries registers, and the operations
  of a transition name nodes. Eligibility (outside every scope, no
  increment or assertion in the closure) keeps pruned nodes away from
  them, but the filter then lives beside that bookkeeping. Before C4 it
  lives beside a bitmap only, hence the order.

## 11. Verification requirements

- **Differential**: every admitted pattern in `match_tests!`, the proptests
  and both matching fuzz targets, in the three compile configurations,
  whole input and byte by byte. A rejected pattern is reported, not counted
  as a pass.
- **Structure**: built without subsumption and before minimisation, the
  control state's live set must equal the exact stream's `raw_active`
  after every byte, and in C4 the registers must equal its rows word for
  word. This ties the table to the engine it is derived from, not only to
  the answers.
- **Subsumption and minimisation**: for every test pattern, the builds
  with and without subsumption minimise to the same table up to
  renumbering (compared after numbering states breadth-first). The
  minimised and unminimised tables agree on every test input.
- **Register representations**: each one-integer or circular register is
  run beside the bitset row and compared after every byte, on the pattern
  families of the sweeps and on inputs with overlapping attempts.
- **Patterns from the literature**, as regression entries:
  `(a|aa){5}`, `a{1,3}a{3}`, `.*(aa){6}` (where a set per counter
  over-approximates); `.*a.{n}b` and `[^\r\n&]{294}` (where XFA
  construction ran out of memory); `.*a{2}` against
  `.*(b a{n}|c d{n})`-shaped patterns (ambiguous against unambiguous);
  `AKIA[A-Z0-7]{16}"` on `AKIAAKIA`, 16 class bytes and a quote (needs two
  counts).
- **Limits**: a test on each side of every limit of section 7; a rejected
  construction leaves the regex usable on its selected engine.
- **End flags**: chunk-end and `finish` results against the exact stream
  for every assertion kind (`assertion_tests` families).
- `bless_memory.py --check` unchanged for regexes compiled without the
  option.

## 12. Performance and memory experiment

Follow [the benchmark method](../docs/research/counting-benchmark-method.md).
Compile outside scan timing; report compile time separately.

- **Corpus**: CRS admission, raw and final states, table bytes, register
  words, construction time, as functions of the limits.
- **Throughput**: the `reengage`, `tier1_assertions` and `tier2` Criterion
  fixtures with the variant forced, against the automatically selected
  engine; Tier 1 both cold and warm; chunks of 1, 16, MTU-like, 16 KiB and
  whole input.
- **Dense candidates**: inputs where the prefilter fires often, since the
  cost of leaving and re-entering a skip is one place the table should win.
- **Many streams**: 500+ patterns per stream, chunks interleaved across
  streams; resident memory and throughput against the current engines with
  their caches.
- **Controls**: patterns where minimisation gains nothing, and patterns
  just above each limit.

### Decision criteria

Proceed past C3 only if the counter-free variant is not slower than warm
Tier 1 on the gate fixtures and clearly faster or smaller in at least one
measured deployment shape (cold start, many streams, dense candidates).
Proceed to a selection proposal only for a structural class with stated
limits and measured crossovers. Default dispatch stays Tier 1, Tier 2,
grouped NFA, Tier 4, NFA until separately reviewed.

### C3 results

`cargo bench --bench compiled_control`, one machine (4 cores), MiB/s,
16 KiB chunks unless said. The repository keeps the method, not the
numbers as a reference: rerun on the target hardware.

The stream loop as C1 had it (a multiplication per step, no scan) ran
every fixture at 323 MiB/s: 0.70 of warm Tier 1 without a prefilter and
0.01 to 0.09 where Tier 1's prefilter skips. Four changes followed:

- **Entries shifted to their row's index** (`u32`, rows padded to a power
  of two): a step is one addition and one load. 323 to 462 MiB/s, the
  speed of warm Tier 1. (Later one load: "Table step" below.)
- **Scan states** (section 8, `Scan`): a state that every byte but a few
  keeps looks for those bytes: up to three (`memchr`), a range of at most
  64 (`memrange`), or up to eight (`memclass`).
- **A pause**: after eight scans in a row that find their byte within 4
  bytes, 128 bytes are stepped through without scanning. Without it the
  fixtures whose awaited byte is frequent fell to 117 to 260 MiB/s. A
  looser rule (four scans within 16 bytes) paused on a digit every 7
  bytes and held `control_tier1_no_prefilter_text` at 443.
- **The needles of the scan state searched last are kept**, and looked
  up again only when the state differs. Looked up from the state on
  every scan, the search could not start before the table loads that
  give the state had finished: 2,568 to 3,175 MiB/s on
  `control_tier1_literal_text`, and 400 to 450 where scans and steps
  alternate (`lf`, `endlf`, `churn`). Moving the search out of the loop
  to free registers gained nothing.

| Fixture | Tier 1 warm | Tier 1 cold | Grouped | Compiled | Compiled / warm |
|---|---|---|---|---|---|
| `literal_sparse` (prefilter never fires) | 45,686 | 43,343 | 48,787 | 44,621 | 0.98 |
| `literal_dense` (prefilter fires every 2 bytes) | 279 | 279 | 90 | 397 | 1.42 |
| `no_prefilter`, `word`, `nonword`, `directional`, `mixed` | 462 | 461 | 17 to 112 | 462 | 1.00 |
| `lf`, `end` | 462 to 467 | | 28 to 56 | 421 to 442 | 0.90 to 0.96 |
| `endlf` | 636 | 632 | 75 | 445 | 0.70 |
| `churn` | 556 | 488 | 57 | 456 | 0.82 |
| `anchored` (dead after one byte) | 462 | 461 | 34 | stops | |
| `control_tier1_literal_text` | 3,746 | 3,622 | 1,934 | 3,175 | 0.85 |
| `control_tier1_no_prefilter_text` | 816 | 808 | 282 | 684 | 0.84 |
| `aws_key_text` | 3,688 | 3,230 | 1,472 | 3,131 | 0.85 |

Other shapes:

- **Short streams, cold.** On the first 64 bytes of each fixture the
  variant is 3.5 to 41 times faster than Tier 1 on fresh memory, and 0.50
  to 0.94 of warm Tier 1 (1.11 on `literal_dense`). On 1,500 bytes: 0.9 to
  8 times cold Tier 1.
- **One byte per chunk.** 102 to 108 MiB/s against 157 to 202 for Tier 1:
  the cost of reaching the table from the regex (four pointers) on every
  call. Not addressed.
- **Grouped NFA.** The variant is 4 to 25 times faster wherever the
  grouped NFA steps, and equal where both skip.
- **Build.** `\bfoo\b`: 17 µs against 3.5 µs without the table. The key
  pattern: 3.4 ms against 31 µs (5,471 raw states; 0.15 ms since C1b).
- **Memory.** A stream is 16 bytes. The CRS tables grew from 2.52 MB to
  7.49 MB with the `u32` padded rows (median 3.2 KiB, largest 1.3 MiB).
  `u16` entries where the largest index fits would halve most of them;
  not done.
- **Not measured**: many streams of many patterns
  (`research_multistream`), and the Callgrind gate, which the change does
  not reach (no grouped or DFA hot path is touched).

Against the criteria: at parity with warm Tier 1 on the plain table loop
and where the prefilter never fires, clearly faster on cold short streams
and on dense candidates, and smaller per stream. Still behind warm Tier 1
on four kinds of fixture, by less than 0.3 except per byte:

- text with a candidate about every 70 bytes (0.85): both look for the
  same byte, but Tier 1 compiles one loop per kind of prefilter, where
  the variant picks the search per state and spills around the call;
- `control_tier1_no_prefilter_text` (0.84): a digit every 7 bytes, so
  some scans still end in a pause;
- `endlf` (0.70), `churn` (0.82), `lf`, `end` (0.90 to 0.96): the awaited
  byte is frequent and the variant mostly steps the table, where Tier 1
  goes faster on `endlf` and `churn`; why was not looked into;
- one byte per chunk (about 0.6).

A counted gap unrolled into a counter-free plan (`foo.{0,100}bar` at
`max_unroll_states` 4096) was not admitted by C3's construction: every
set of offsets at which `foo` was seen is a raw state. C1b admits it.

### C1b results

Subsumption as in section 6, step 5. Every test pattern admitted both
ways has the same table with and without it (`check_pruning`, run on
every `match_tests!` entry the variant admits).

CRS, default unrolling, raw cap 16,384 (`crs_report`):

| | Without | With |
|---|---|---|
| Admitted | 259 | 260 |
| Raw states explored, admitted patterns | 93,888 | 63,940 |
| Build, admitted | 0.34 s | 0.41 s, of which 0.09 s the pattern newly admitted |
| Build, rejected | 0.45 s | 0.57 s |
| Most work of an admitted build | 2.7 M | 11.2 M (the same pattern) |

The patterns admitted both ways build in 0.32 s against 0.34 s. Single
patterns move both ways: up to 8 ms faster where sets are pruned (rule
with 9,854 raw states: 12.4 to 4.6 ms), up to 6 ms slower where the
relation finds little. The rejected ones cost more because pruned sets
repeat more often before the cap is reached. The work limit stays at
2^25.

Unrolled shapes (`max_unroll_states` 4096 unless said):

| Pattern | Without | With |
|---|---|---|
| Key pattern (default unrolling) | 5,471 raw, 3.4 ms | 27 raw, 0.15 ms |
| `\bfoo\b` (default unrolling) | 17 µs | 23 µs |
| `foo.{0,100}bar` | rejected (raw states) | 505 raw, 506 states, 16 KiB, 1.6 ms |
| `\bfoo\b.{0,100}\bbar\b` | rejected | 796 raw, 788 states, 25 KiB, 2.4 ms |
| `(?:foo\|bar).{0,200}(?:baz\|qux)` | rejected | 1,408 raw, 1,409 states, 88 KiB, 7 ms |
| `foo.{0,1000}bar` | rejected | 5,005 raw, 5,006 states, 156 KiB, 82 ms |
| `a.{0,1000}c` | rejected | 1,003 raw, 1,004 states, 16 KiB, 48 ms |
| `(ab\|c){5,300}x` | 602 raw, 3.2 ms | 12 raw, 13 states, 6.7 ms |
| `foo.{10,100}bar` | rejected | 12,504 raw, 989 states, 31 KiB, 12 ms |
| `foo.{0,100}bar.{0,100}baz` | rejected | rejected (raw states) |

So one bounded gap with a minimum of zero costs about one state per
offset times the progress in the literal before it, and is admitted up
to a gap of a few thousand. Two things are not covered and wait for
registers (C4): two gaps in sequence, whose offsets multiply, and a gap
with a minimum, whose mandatory part keeps a set of offsets (12,504 raw
states for a minimum of 10). The relation is quadratic in the nodes of a
chain: a gap of 1,000 takes 10 to 16 M work, most of the build, and
`foo.{0,1000}bar` is about the longest that fits the budget.

Review (a second reading, with random patterns and mutations of the
relation): no difference between pruned and unpruned tables on about
500,000 random patterns. Two defects fixed: a relation over its budget
could exhaust the exploration's work and reject a build admitted without
pruning; and the tests let four of nine wrong relations pass, which
`subsumption_corner_patterns` and a random comparison now catch.

Throughput of `foo.{0,100}bar` (MiB/s, 16 KiB chunks, Tier 1 compiled
with the same unrolling): over text 3,144 against 3,659 for warm Tier 1
(the gap is seldom entered; as `aws_key_text`); entered every 150 bytes
and never left, 599 against 321.

### C4 results

Counted scopes as in section 6 (steps 3, 6, 7 "as built") and section 8.
Registers are the grouped stream's rows, one bit a count: C5 looks at
cheaper forms.

Checks: against the NFA and the `regex` crate on every `match_tests!`
entry admitted, at every chunk split; live set and registers equal to
the grouped stream's rows after every byte, on unmerged and unpruned
builds (`counted_states_are_the_grouped_rows`); the counted construction
against the counter-free one on plans without counters
(`the_general_construction_agrees_without_counters`); random counted
patterns; `fuzz --batch` seeds 0 to 9,000 with `--compiled-control`.

CRS, raw cap 16,384 (`crs_report`):

| | Before C4 | C4 |
|---|---|---|
| Default unrolling (285 compile): admitted | 260 | 275 (7 raw states, 3 work) |
| Repetitions kept as counters (285 compile): admitted | 234 | 274 (2 shared analysis, 3 raw states, 6 work) |
| Build, default unrolling: admitted / rejected | 0.41 / 0.57 s | 0.74 / 1.06 s |
| Slowest build | | 0.19 s (a rejected one, at the work limit) |
| Largest table | | 2.0 MiB (5,051 states, 2,516 with registers, 2,597 actions, one register word) |

No pattern is rejected for dependent increments, outcome combinations
or register words. The work of a counted build was first counted as the
counter-free one is, and builds that reached the limit took up to
0.43 s; a combination is now charged for its allocations and lookups.

Patterns of the C1b table at the default unrolling (counters kept):

| Pattern | States (with registers) | Actions | Plan bytes | Stream bytes |
|---|---|---|---|---|
| `foo.{0,100}bar` | 14 (7) | 13 | 1,794 | 48 |
| `foo.{10,100}bar` | 14 (7) | 12 | 1,926 | 48 |
| `foo.{0,1000}bar` | 14 (7) | 13 | 1,794 | 160 |
| `foo.{0,100}bar.{0,100}baz` | 38 (27) | 50 | 5,710 | 64 |
| `\bfoo\b.{0,100}\bbar\b` | 18 (9) | 10 | 1,868 | 48 |
| `(?:foo\|bar).{0,200}(?:baz\|qux)` | 20 (9) | 17 | 3,118 | 64 |
| `a.{0,1000}c` | 6 (3) | 9 | 1,106 | 160 |
| `(ab\|c){5,300}x` | 5 (3) | 6 | 1,232 | 112 |

The two shapes C1b left out are admitted: gaps in sequence and a gap
with a minimum. The control no longer grows with the bound; the stream
does, by a bit a count.

Counter-free throughput after C4 (the stream grew from 16 to 32 bytes
and the loop has one more exit): the synthetic fixtures are where C3
left them (462 MiB/s); the three text fixtures read 2 to 5 % lower
(3,072, 651 and 3,056 MiB/s against 3,175, 684 and 3,131), not yet
told apart from run-to-run noise. Throughput of the register states is
not measured here: that is C5, against Tier 2 and the grouped NFA.

Review (a second reading, with its own patterns and mutations of the
construction): no wrong answer on 104 hand-written and 3,200 random
counter-rich patterns, each under six compilations and six sets of
limits, nor on 122,000 further fuzz seeds. Fixed after it: the work
limit was looked at once a row, and a row of many classes and four
increments could cost twelve times the limit (3 s before the
rejection; now 0.4 s, the limit being looked at for every combination);
the table was allocated before its size was checked; the dump did not
show final probes. Of 43 wrong constructions the tests let nine pass;
they now catch them (merge and the two probes, registers of several
words, a byte table in a counted body, dead states that count, the
limits at their exact values).

Known cost: a state with registers steps through a slower loop, with no
scan; the certain probe runs once a chunk.

### C5 results

Three things were built, each after a measurement showed where the time
went; one was measured and left out.

- **Registers of one count** (section 8). `a.{0,1000}c` keeps one word
  instead of 16. On CRS with counters kept, 164 registers of the 39
  plans that have some are one count; their streams take 228 words
  against 242. The gain in memory is small there because CRS counts are
  short; the gain in time is that an increment is an addition.
- **A short way of running actions** when every register of a plan is
  one count: no temporaries sized by the registers.
- **Runs** (section 8, "as built").
- **Not built: circular rows.** They make the shift of a wide row
  constant-time. No fixture is bound by that: a wide row that only
  counts up is covered by a run, and elsewhere the cost of a step is the
  interpretation of the action, not the shift (the profile of a two-word
  row is flat).

`cargo bench --bench compiled_control -- compiled_control_counted`,
MiB/s, 16 KiB chunks, default compilation (counters kept at the default
unroll limit). "Default" is the engine selected without the variant
(Tier 2, or the grouped NFA for the two-gap and rule patterns). Measured
after the branch was moved onto a newer main (see "Revision on a newer
main" below): Tier 2 is about 2.5 times faster inside a gap there than
when C5 was first measured, and the default column says so.

| Fixture | Default | Grouped | C4 | C5 |
|---|---|---|---|---|
| `tier2_gap_once`, `tier3_gap_once`, `tier3_two_gaps_once` (one candidate, then none) | 28,500 to 37,500 | 28,500 to 31,100 | 30,000 to 33,800 | 34,100 to 38,000 |
| `tier2_gap_text`, `tier3_gaps_text` | 3,018, 1,671 | 1,870 | 3,060 | 3,284 |
| `tier3_rule_text` | 479 | 478 | 952 | 955 |
| `tier2_dense_candidates`, `tier3_dense_candidates` | 161, 100 | 100 | 165 | 296 |
| `tier3_candidate_run` | 139 | 139 | 461 | 462 |
| `control_tier2_live_counter` (`a.{0,1000}c`, a count live at every byte) | 74 | 7 | 8 | 53 |
| `control_tier3_live_instances` (`(ab\|c){5,300}x`, rows of five words) | 15 | 16 | 27 | 25 |
| `gap_entered` (`foo.{0,100}bar`, entered every 150 bytes, plain bytes inside) | 301 | 26 | 50 | 1,713 |
| `gap_entered_near` (a `b` or an `f` every six bytes inside) | 279 | 24 | 47 | 109 |
| `gap_min_entered` (`foo.{10,100}bar`, a row) | 300 | 26 | 34 | 672 |
| `gap_min_entered_near` | 277 | 16 | | 55 |
| `tier2_word_boundary_gap_once` (`\bfoo.{0,100}bar`) | 2,015 | 25 | 461 | 461 |
| `tier3_no_prefilter_gap_once`, `tier3_no_prefilter_start` | 1,820, 1,843 | 1,830 | 461 | 460 |

The C4 column is from the older main (the variant's own code, which the
move did not change). Its three `gap_entered` rows were taken with
registers of one count already in, before the short way and the runs.

Reading:

- The variant is at or above the default engine where a gap is entered
  seldom, where its bytes are plain (5.7 times on `gap_entered`, 2.2 on
  `gap_min_entered`), on dense candidates and on the rule pattern.
- It is below on four kinds of fixture:
  - `gap_entered_near` and `gap_min_entered_near` (109 and 55 against
    about 280): the bytes to look for come every six bytes, so most
    bytes are stepped, and a step that runs an action costs several
    times what Tier 2 now spends on a live counter. Before the newer
    main the first of these was level (108 against 115).
  - `control_tier2_live_counter` (53 against 74), for the same reason.
  - The three fixtures of the last two rows, which are not about
    registers: the stream never leaves the start states, and those are
    not scan states (two of them because the states differ in the
    previous-byte class, open question 3; the third because the first
    byte is a class of 36). The default engines search for an inner
    literal there.
- So the cost that is left is the step that runs an action. A run avoids
  it where the bytes are plain; nothing does where they are not.
- Against the same gap unrolled (C1b: 506 states, 16 KiB, a stream of 32
  bytes): 14 states, 1.8 KiB and 40 bytes; about 3,300 MiB/s both ways
  over text and 1,713 against 602 inside the gap. With runs the register
  form is the better default for a gap; unrolling keeps the advantage
  only where the bytes inside the gap are dense in candidates (about
  600 against 109).
- Runs on CRS with counters kept: 335 states of 5,086 with registers (71
  at the default unrolling). They were 10 (and 4) before the searches
  for the first byte outside a small set: most counted bodies there are
  classes whose complement is too large to search for (`\s{0,10}`,
  `[0-9]{n}`). Bodies such as `[^x]{n}` have had runs from the
  start.

#### Revision on a newer main

The branch started from a main that has since gained fat LTO with one
codegen unit, the rules of `docs/hot-loop-kernels.md`, a faster Tier 2
and the inverted searches. Moved onto it, the variant's counter-free
loop was up to 17 % slower than at C4 although its source had not
changed in meaning. What was found, each with `scripts/perf.py wall`
against a pinned commit:

- **The search of a scan state was no longer inlined.** C5 gave
  `Needles::find` a second caller (the runs), and the compiler then left
  it out of line: the loop saved and restored its variables around
  each search. `find` is now always inlined; the searches for all bytes
  but a few, which only runs use, stay out of line. 12 to 17 % on
  `control_tier1_no_prefilter_text`, `literal_dense`, `churn` and the
  `lf` and `end` fixtures.
- **One loop for plans with and without registers.** The loop is now two
  functions chosen once a chunk by a constant (`chunk_in::<COUNTED>`),
  as the kernel rules ask: the one without registers has no test for
  register states.
- **`chunk` and `finish` are out of line**, as for the other engines
  that are not Tier 1 to 3, so that the dispatcher stays thin.
- **A stream that is decided returns at once**: an anchored pattern fed
  a long input paid the call into the loop for every chunk (the three
  anchored fixtures: about twice as fast).

Counter-free plans, MiB/s, against warm Tier 1 of the same build:

| Fixture | Tier 1 warm | Compiled | Ratio |
|---|---|---|---|
| `control_tier1_literal_text`, `aws_key_text`, `gap_text` (unrolled) | 3,940 to 4,000 | 3,340 to 3,370 | 0.85 |
| `control_tier1_no_prefilter_text` | 817 | 646 | 0.79 |
| `churn` | 565 | 457 | 0.81 |
| `literal_dense` | 267 | 414 | 1.55 |
| `gap_entered` (unrolled) | 324 | 602 | 1.86 |
| assertion fixtures without a scan (`word`, `mixed`, ...) | 461 | 461 | 1.00 |
| `lf`, `end` | 462, 476 | 444, 430 | 0.96, 0.90 |
| `endlf` | 644 | 462 | 0.72 |

Against the C4 commit built on the same main, the four counter-free
text fixtures are 1 to 4 % faster: the move cost nothing once the search
was inlined again. (The earlier note here, that the loop kept its place in
memory since C4, stands: the register loop takes it by value.)

Verification after the move: the workspace tests in release and the
engine's in debug, clippy, the Callgrind gate against the new main (83
cases, none regressed), `fuzz --batch` on 29,000 seeds with
`--compiled-control` and 9,000 with counters kept.

Checks: section 15, claim 4. Of 22 wrong versions of the rules (which
count is kept, when; the bounds of a run; what a run requires of the
action), the tests caught 16 at first and 20 after the patterns they
pointed to were added (two counts meeting in a row that keeps the
smallest; a state kept below `min` only; two counts far apart in a
row).

Review (a second reading, with its own generator and 35 further wrong
versions): no wrong answer on about 98,000 plans with registers and
19.6 million inputs, each against the oracle and against the same plan
with rows only, nor on 60,000 further fuzz seeds in two compilations.
What it changed:

- The two wrong versions left above had been called unreachable here.
  Both are reached: an increment does take two rows
  (`x(?:ab?|x[ab]){2,3}y`), and a state kept from `min` on only is
  entered with a count below it (`(?:#[^#]{6,}[^#]|[^#]q)x`). The code
  was right and the tests blind.
- Ten of its 35 wrong versions passed the tests: the layout after a
  scope of many counts becomes one count, the smallest count of two
  rows, and five conditions of a run that only a body with a loop inside
  exercises. `counts_and_runs_on_corner_patterns` now has the patterns.
- A state that every byte keeps had no run (no byte to look for was
  taken as not searchable): `^x.{100,200}$` now runs to the count's
  bound.
- Finding the runs looked at an entry once per class that has it; now
  once per row, at most 256 steps an entry of the table.

CRS build time with counters kept: 0.89 s admitted, 1.25 s rejected
(C4: 0.90, 1.27); admission unchanged (274, and 275 at the default
unrolling).

Not decided here: the unroll limit the variant should compile with. At
the default (32) these gaps stay counted and are admitted with registers
since C4; the C5 results compare the two forms of one gap.

### Scan results

Shared scans (section 8, "Scan": as built after C5), after the C5
results showed the variant four times slower than the default engines
where the start states differ in the previous-byte class.

MiB/s, 16 KiB chunks. "Before" is the variant at the commit before.

| Fixture | Default | Before | Shared scans |
|---|---|---|---|
| `tier2_word_boundary_gap_once` (`\bfoo.{0,100}bar`, one candidate) | 2,006 | 461 | 35,700 |
| `tier3_no_prefilter_gap_once`, `tier3_no_prefilter_start` | 1,815, 1,842 | 461 | 35,600, 38,400 |
| `word_gap_text` (`\bfoo.{0,100}bar` over text; new) | 508 | | 2,950 |
| `word_text` (`\bfoobar\b` over text; new; Tier 1 warm) | 462 | | 3,149 |
| `control_tier1_no_prefilter_text` (`\d+\.\d+\.\d+\.\d+:\d+`; Tier 1 warm) | 817 | 646 | 1,820 |
| `tier2_dense_candidates`, `tier3_dense_candidates` | 160, 101 | 296 | 425 |
| `literal_dense` (Tier 1 warm) | 267 | 414 | 454 |
| `word_gap_entered` (`\bfoo.{0,100}bar`, the gap entered every 150 bytes; new) | 288 | | 67 |
| `scans_alternate` (`\d+\.\d+` over `1aaaa.a`; new; Tier 1 warm; see the review) | 1,002 | 860 | 391 |

Every other fixture of both groups is within about 3 % of before, but
`nonword` (19 % faster) and `end` (5 % faster).

- The three fixtures the C5 results left at 461 against about 1,900 are
  now at 35,000 and more: the stream no longer steps through its start
  states.
- `control_tier1_no_prefilter_text` was not a target: the state after a
  digit shares a scan for `.` with the start state, which looks for ten
  digits. The variant was at 0.79 of warm Tier 1 there and is at 2.2
  times.
- The dense fixtures gained from changes to the pause, not from shared
  scans. Shared scans made them necessary: with more scan states, the
  fixtures whose bytes are frequent (`\bfoo\b` over ` fooX !fooX `)
  lost 5 % to scans that did not pay. Now, after a pause, two scans
  that do not pay start the next pause (it took eight), and a pause
  that follows a pause is twice as long, up to 4,096 bytes, until a
  scan pays. A scan in another state than the last counts as not
  paying below eight bytes instead of four: it costs about four times
  a scan in the same state (the review's measure: 47 cycles against
  12).
- **The rule that leaves a shared scan out was found by measuring.**
  With every shared scan kept, the literal text fixtures were 25 to
  80 % slower: the state after `f` of `foobar` shares a scan for `o`
  with the start state, and stops at every `o`. Leaving a shared scan
  out whenever a state of it scans alone lost the gain on the address
  pattern above. The rule kept compares the numbers of bytes looked
  for.
- The loop has two more instances (with shared scans, without), chosen
  once a chunk like the two for register states: the test for a shared
  scan in a loop that has none cost 8 % on `tier3_rule_text`.
- **Left: `word_gap_entered`, 67 against 293** (and 1,717 for the same
  gap without `\b`). Inside the gap the stream alternates between two
  register states, after a word byte and after another, and neither has
  a run: the bytes that keep each are the word bytes, not a set that is
  looked for. It is the same shape one level up, a run shared by states,
  and is not built.

CRS (counters kept): 785 scan states in 182 of the 274 plans, 320 of
them shared, in 47 plans. Build time 0.94 s admitted (0.89): the search
for scans goes by byte class, a state costing a sort of its classes and
at most four passes over them against four states. It is not charged
to the work limit; the limits on the table bound it.

Checks: every plan built in a test is checked for what the stream
relies on (from a scan state, a byte not looked for leads to the same
state from every state reached without one, at most four of them, none
of them `MATCH`, `DEAD` or a register state; a scan is shared exactly
when another state is reached). Of 19 wrong versions of the search, the
rule and the loop, the tests catch 16; the three left change no result
(groups of five, the order the successors are tried in, what counts as
a scan that paid). `fuzz --batch`: 30,000 seeds and 12,000 with
counters kept.

Review (a second reading, with its own generator: about 140,000 plans
and 6 million stream runs against the oracle and against stepping, 59,000
of the plans with shared scans, and 25 wrong versions): no wrong answer.
What it changed:

- **Lines of one width locked the stream out of scanning.** With one
  scan after a pause, an input with the byte looked for right after
  each pause (lines of 130 to 133 bytes for a pause of 128) paused
  again every time: 470 MiB/s where the commit before ran at 10,000.
  Two scans after a pause, the second of which runs a whole line. The
  bench has the input (`lines_132`).
- **Two scan states that alternate.** `\d+\.\d+` over `1aaaa.a`
  repeated: the state after the digit scans for `.`, four bytes on,
  which counted as paying, and the start state for the digit, two bytes
  on; 196 MiB/s, below the table's speed, against 884 before (one scan
  for the digit every seven bytes). With the higher mark for a scan in
  another state the stream pauses: 391, the table's speed
  (`scans_alternate`). The 884 is not got back: the choice between the
  two scans is made when the table is built, by the number of bytes,
  and this input is the one where it is wrong. (Pair scans, below, get
  it back and more.)
- **A scan called shared with no state to share it.** Trying one more
  state could only add its disagreements to the bytes looked for, and
  the larger set could happen to be one that is looked for when the
  state's own was not (`[a-zA-Z][A-z]x`: the range from `A` to `z`).
  The result was right and the check of the tests stopped on it. Each
  of the states added must now be reached.
- Five of its wrong versions passed the tests: groups of two, three and
  five states, the label of the dump, and the pause. The tests now have
  patterns with three and four states in a scan, the label, and the
  loop with registers and shared scans on every pattern of
  `scan_states_agree_on_long_inputs` (it had one pattern).
- The comments that still described a scan state as one that every byte
  but a few keeps.

### Pair scan results

Pairs for shared scans (section 8, "Scan", the paragraph on pairs),
with the two-byte searches of `memrange.rs` and `memclass_pair.rs`.
What led there: on `scans_alternate` the stream took turns between the
shared scan for `.` and the start state's scan for digits, each a few
bytes long, and no rule fixed when the table is built can choose
between them (on the random text of `control_tier1_no_prefilter_text`
the shared scan is the right one). Per MiB, the shared scan for `.`
stops at 150,000 dots on `1aaaa.a` and 14,800 on that text; the pairs
(a digit or a dot, then a dot) occur 0 and 2,300 times. A run-time
fallback was tried first (leave shared scans out for 4 KiB when they
stop paying): it got `scans_alternate` back to about 850 MiB/s, but moved
other fixtures by up to 15 % through code placement, and the pairs make
it needless.

MiB/s, 16 KiB chunks; "Before" is the variant at the commit before,
"Default" the engine selected by default (Tier 1 warm, or `auto`).

| Fixture | Default | Before | Pairs |
|---|---|---|---|
| `scans_alternate` (`\d+\.\d+` over `1aaaa.a`) | 1,077 | 392 | 18,815 |
| `nonword` (`\Bfoo\B` over ` foo ! foo `) | 461 | 571 | 12,951 |
| `control_tier1_no_prefilter_text` | 842 | 1,806 | 4,762 |
| `word_text` (`\bfoobar\b`) | 461 | 3,137 | 5,887 |
| `word_gap_text` (`\bfoo.{0,100}bar`) | 500 | 2,901 | 5,749 |
| `word_gap_entered` | 232 | 68 | 67 |
| `tier2_word_boundary_gap_once` | 2,030 | 35,900 | 35,200 |

- `nonword`'s shared scan for `f` stopped at every `f`; each follows a
  space there, so none leaves the states. The pairs (a word byte or
  `f`, then `f`) never occur in it.
- The fixtures where the scan's bytes are rare keep the speed of
  `memchr` (`tier2_word_boundary_gap_once`, the `_once` fixtures): the
  search for the bytes comes first, and the pairs only after a stop
  that did not leave. Replacing it by the pair search would cost them
  a half (`memrange_pair`, 21 GiB/s against 39 for `memchr` on this
  host) to two thirds (`memclass_pair`, 13 GiB/s).
- With the default layout, five fixtures without a false stop moved
  by 5 to 12 % (`word_gap_entered`, `word_gap_entered_near`,
  `gap_min_entered_near`, `tier2_anchored_gap_once`, `literal_sparse`);
  built with every function and loop aligned to 64 and 32 bytes (`-C
  llvm-args=-align-all-functions=6 -align-all-nofallthru-blocks=5`, both
  sides), they are within 2 % (`literal_sparse` 13 % faster), and the
  gains above stay. Every other fixture is within about 2 %.
- Build: the pairs of a shared scan are built only once it is kept
  (building them for every candidate cost 11 to 38 % of the CRS build
  time). CRS build time of the admitted patterns, at the raw caps of
  `crs_report`: 2 to 8 % above before at caps 1,024 and 4,096, 2 to 3 %
  at 16,384 and 65,536 (0.923 s against 0.904 s at 65,536 without
  pruning); admission and scan states unchanged.

Checks: every plan built in a test is checked for its pairs (each pair
on which the stream may leave the states is looked for; the bytes the
pairs take as looked for are exactly the scan's). `pair_scans_agree`
runs periodic inputs whose bytes looked for mostly do not leave, with a
match planted at the start, the middle, across a chunk boundary or at
the end, or none, whole and in chunks of 1, 17, 1,500 and 16 KiB, unrolled and
with counters kept (one with registers beside a search for two ranges),
and checks for each run in chunks long enough to scan that pair
searches ran, or that none did where the filler stops the scan only
where it leaves. Its matches carry the byte that decides them, so the
state a pair scan leaves the stream in never decides them:
`pair_scans_rebuild_the_state` has inputs that would match from the
state the scan started in, at the end of a chunk without a pair and at
a pair that begins with a byte looked for, for two ranges and for a
class table. Of 7 wrong versions of the construction and of the stream,
the tests catch 6; the seventh (searching from the byte found instead
of the one before) changes nothing, the pair of those two bytes being
known not to stop the search. The two the review tried (no step on the
last byte of a chunk without a pair; none on the byte before a pair
that begins with a byte looked for), which only older tests caught,
`pair_scans_rebuild_the_state` catches, each case the one it is for.

The review of the change found no wrong result. It measured what the
fuzzer reaches: of seeds 0 to 15,000 of `rethoc fuzz
--compiled-control`, 82 stop in a shared scan and 18 run a pair search
(89 in all), the inputs being shorter than about 128 bytes and a scan
needing 16 bytes ahead (`SCAN_MIN`). Its own probe, 60,000 random
patterns of `\b`, `\d` and `\.` over inputs of 16 to 616 bytes from a
few bytes, whole and in chunks of 1, 17 and up to 40, built 6,789 plans
with shared scans, of which 5,724 ran pair scans, without a mismatch.

### Chunk entry

What separates the variant from warm Tier 1 on `aws_key_text`: an `A`
every 69 bytes, one scan state (`memchr` for `A`), then a step or two
back to it. Measured with code alignment pinned, as `.cargo/config.toml`
now does; compiled over Tier 1 warm:

| Chunks | Ratio |
|---|---|
| 16 KiB, whole, 1,500 bytes | 1.16 to 1.19 |
| 16 bytes | 1.94 |
| 1 byte | 1.80 |
| short streams, 64 and 1,500 bytes | 1.33, 1.39 (1.16 at 1,500 with another window each pass) |

- **Long chunks: the general loop.** Both engines make the same `memchr`
  calls and the same branch misses (17,300 a MiB). The variant runs 84
  instructions a candidate in its loop against Tier 1's 45:
  - the dispatch on the kind of search, through a jump table;
  - the loop's variables saved around the search;
  - the pause's bookkeeping;
  - the table's base reloaded from the stack at every step.

  A loop of Tier 1's shape for this plan's shape (one scan state for one
  byte, no pause; a measurement, not kept) runs at Tier 1's speed:
  863,000 cycles a MiB against 882,000. So the gap is the loop's
  generality, not the table. Removing only the dispatch gains 1 %. A
  table by byte, without the class lookup, is 3 to 4 % slower (open
  question 1).
- **Short chunks: the cost of a call.** A call costs 139 instructions
  more than Tier 1's, whose chunk is inlined in the dispatcher:
  - the plan found again from the regex, with the call: 31;
  - `chunk_in`'s six saved registers and its frame: 47;
  - `needles_of` for the first scan of every chunk: about 20, with the
    variables saved around it.

The matcher now holds the plan, looked up when it is made; `chunk_in` is
unchanged (the same machine code). On the cases a call reaches:

- **16-byte chunks:** 5 % faster where the stream scans (`aws_key_text`,
  `literal_sparse`, `no_prefilter`).
- **Short streams:** 2 to 11 % faster at 64 bytes, up to 10 % at 1,500.
- **Streams decided at the first byte** (`anchored`,
  `tier2_anchored_*`): 8 to 21 % faster.
- **16 KiB chunks:** unchanged.

Starting `chunk_in` with the needles of the state it starts in would
remove `needles_of` from the first scan: 10 % at 16 bytes instead of 5,
and up to 22 % on short streams. Left out because of what it does to the
loop. Whatever the form of the first value (bounds of the loop, or
`needles.get`), the compiler then allocates the loop's registers
differently and keeps the place of a search on the stack across the
call. The instructions are the same, and long chunks get 2 % slower
(2 to 5 % on the text fixtures).

### One scan state

The plans whose only state that needs more than a table step is one
scan state, not shared, are 31 to 40 % of those admitted at default
compilation: 84 of 275 in CRS, 1,664 of 5,354 in ET Open, 249 of 624
in Snort. In about four of five the scan is the start state's, waiting
for the first byte of a match, and Tier 1 has a prefilter for the same
bytes: `\.exe$`, `(?i)select`, `aws_key_text`. In the others it is a
later state's, where Tier 1 has none: the `\n` after `(?m)^`, the
delimiter of a `[^/]*` after an anchored prefix.

For these plans the loop has the search built in, one instance for each
kind (`memchr`, `memchr2`, `memchr3`, `memrange`, `memclass`). It
neither looks up needles nor dispatches on their kind. It pauses as the
general loop does but for the first scan of each call, which the
general loop takes for a scan of another state (`SCAN_CLOSE_OTHER`, 8
bytes) and this one for a scan of the same (`SCAN_CLOSE`, 4): speed
only, one step at most a chunk. The general loops are unchanged, the
same machine code. (A first version, with the needles looked up in a
function of its own, placed the blocks after the searches in another
order: a plan with two scan states for a byte each, `query_text`, was
3 % slower.)

Compiled control over Tier 1 warm on `aws_key_text` (cycles, perf
probe):

| Chunks | Before | One scan state |
|---|---|---|
| 16 KiB | 1.14 | 1.02 |
| 16 bytes | 1.88 | 1.58 |
| short stream, 64 bytes | 1.37 | 1.19 |

On the bench, against the general loop:

- **Fixtures of this shape:** 10 to 12 % faster in 16 KiB chunks
  (`aws_key_text`, `control_tier1_literal_text`, `gap_text`, and
  `lines_132`, whose scan is a later state's); 15 and 20 % in 16-byte
  chunks (`aws_key_text`, `literal_sparse`); short streams 5 to 17 %
  faster (`lf`, `end` and `endlf` 9 to 11 % at 64 bytes). Where the
  bytes looked for are frequent and the scans pause (`literal_dense`,
  `lf`, `end` in 16 KiB chunks), unchanged.
- **Other plans:** unchanged. Their loops are the same machine code,
  and only a plan without shared scans tests at each call for one scan
  state (without register states here, with them too since the next
  paragraph): one comparison (`no_prefilter` and `word` in 1- and
  16-byte chunks, 0 %). Tested before the tests for register states
  and shared scans, it cost those two 3 to 6 % there.
  `query_text`, two
  scan states of their own over text, runs the general loop of that
  kind: unchanged, and 3.7 times as fast as Tier 1, which steps
  through the `[^&]*`.
- **1-byte chunks:** 17 % slower on this shape, the dispatch on the
  kind of search at every call (about 6 cycles of 35).
- **`literal_sparse` in 16 KiB chunks and whole:** 1.5 and 4.4 % slower,
  one `memchr` a chunk at 50 GB/s; the same loop measured 3.4 % faster
  there in an earlier run.

What remains at 16 KiB is about the pause's bookkeeping: the loop of
Tier 1's shape without pauses ran at 863,000 cycles a MiB, this one at
891,000, Tier 1 at 876,000. At 16 bytes it is the call: `chunk_in` is
out of line, with its frame and saved registers.

**With register states.** A plan with one scan state of its own and
register states beside it runs the loop of the register states with the
same built-in searches. Such plans are 1.5, 3.9 and 16.3 % of those
admitted in CRS, ET Open and Snort; in Snort mostly line rules such as
`(?ims)^HELP\s[^\n]{500}`, which wait for `\n`. Against the general loop
with register states (`compiled_control_counted`, which now also feeds
`tier2_gap_text` in 16-byte chunks):

- **Over text, where the stream mostly scans:** 11 % faster in 16 KiB
  chunks (`tier2_gap_text`, `tier3_gaps_text`), 6 % with `memclass`
  (`tier3_rule_text`), 17 % in 16-byte chunks (`tier2_gap_text`). Over
  Tier 2, the default engine there: 0.79 in 16 KiB chunks (was 0.90),
  1.09 in 16-byte chunks (was 1.32).
- **Where the time goes to the register states, to pauses or to one
  `memchr` without a hit** (`gap_entered`, dense candidates, `*_once`):
  unchanged.

### Table step

A plan without a scan state steps through every byte. In CRS these are
mostly lists of keywords, up to 440 states (bot names, SQL functions,
URL schemes): 14.5 % of its admitted plans are such and unanchored,
against 1 to 2 % in ET Open and Snort. The bench had none over text; it
now has `keywords_text`, the methods of HTTP (`(?i)(?:get|post|...)xyz`,
the suffix to keep them from matching), 41 states.

A loop of their own, without the scan's tests and variables (one more
instance, with `scan_end` known to be `dead_end`), ran at 7.0 cycles a
byte, as the general loop. The steps wait on each other: the state is
the index of the next load. Indexed with the state plus the class, a
step waited for a copy of the state, the addition and the load, 5
cycles for a load with an index on the machine measured (Haswell): 7.

Now the column of the byte's class comes first, from the byte alone,
and the state is the index in it: a step waits for its load only, 5.0
cycles a byte, in every loop. Against the loop before (Criterion, all
compiled cases, two rounds):

- **Where the stream steps:** 26 to 29 % faster (`word`, `lf`, `end`,
  `mixed`, `churn`, `literal_dense`, `gap_entered`, `keywords_text`),
  22 % in 16-byte chunks (`keywords_text`), 20 to 29 % for counted
  plans with dense candidates (`tier3_candidate_run`,
  `tier*_dense_candidates`), 21 to 28 % on short streams of 1,500 bytes.
  On `keywords_text` compiled control takes 0.76 of Tier 1's time (was
  1.07); Tier 1 has a `memclass` prefilter for the first bytes there.
- **Where it mostly scans:** `query_text`, a step or two between scans
  for frequent bytes, 4 to 6 % slower: the registers of its scan path
  are allocated otherwise. `literal_sparse` 3 to 4 % (one `memchr` a
  chunk); `aws_key_text`, `gap_text`, `lines_132` 1 to 2 %; 1-byte
  chunks 2.5 %.

A step now has two bounds checks: the start of the column, and the
state in it. Tables padded to 256 entries, so that every column starts
in them, let the compiler drop the first: 14 instructions a step
instead of 16, but `query_text` was no faster and `keywords_text` 3 %
slower. Left out.

## 13. Open questions

1. Table layout: by byte class (smaller) or by byte (no class lookup).
   On `aws_key_text`, by byte was 3 to 4 % slower (section 12, "Chunk
   entry").
2. Whether the outcome combinations need pruning beyond the table of
   section 5, for patterns with many live counters.
3. Whether `Scan` can cover states that differ only in the previous-byte
   class. Answered: shared scans (section 8, "Scan"; section 12, "Scan
   results").
4. Default compilation for the variant: unrolled (larger control, no
   registers) or counters (smaller control, registers). The probe shows
   neither dominates.
5. Multi-pattern: [the engine goal](../research_notes/engine-goal.md)
   prefers designs that compose to one pass over a rule set. A table per
   pattern does not; a product of tables multiplies states. XFA's bits for
   `.*A.*B` shapes and Hyperscan's decomposition are the known ways around
   it and are out of scope here.

## 14. Prior work in the repository's collection

Read on 2026-12-12 in `research_notes/regex-matching-research-2020-2026/text/`
(file names below without the `.md`). Line numbers refer to those
extractions. The key quotations were checked against the files; the rest
is as reported by a first reading and should be re-read before it is
relied on in a proof.

### The same shape

- **XFA** (`2008-sp-smith-xfa-extended-automata`): a DFA with scratch
  memory (bits, counters) and update instructions on transitions, built
  from an NFA by determinising transitions and then the data domain. The
  closest published design. Differences: its construction is partly manual;
  it determinises the data, so `.*a.{n}b` runs out of memory while building
  (1894-1899) and counter-based signatures were left out of its evaluation;
  we keep the counts as a bitset that is never determinised. It states that
  minimisation "is not possible for XFAs as there is no single canonical
  minimal form" (1042-1044), which supports leaving control states with
  registers unminimised (section 6, step 6).
- **Counting-set automata** (`2020-oopsla-turonova-counting-set-automata`):
  control states are subsets of the counting automaton's states, registers
  are sets of counts, guards test the smallest and largest count. Built
  ahead of time, as here. Two things to take: a transition is generated
  only for guard combinations that occur on the transitions involved, and
  unsatisfiable combinations are dropped (1193-1198, 1351), which is the
  outcome scheme of section 5; and because guards read only the
  extremes, a set can be an offset and a queue with constant-time
  operations (272-280), an alternative to a wide bitset. One thing to
  avoid: with one set per counter the construction over-approximates
  unless the automaton is "uniform" (1421-1427), and `(a|aa){5}` is not. Our
  rows are per state, as in the exact grouped engine, which is why the
  structure check of section 11 is against those rows.
- **Synchronizing counting** (`2023-fossacs-holik-synchronizing-counting`):
  the class for which the determinised automaton does not replicate
  counters (definition at 908-909). Every one-class body is in it. It gives
  cheap sets, not a single integer, and its determinisation can be doubly
  exponential in the pattern, which is the reason for section 7.

### Deciding that one integer is enough

- **Counter-unambiguity**
  (`2022-pldi-kong-hardware-codesign-inmemory-matching`, definition 3.1 at
  572-579): a state is unambiguous when no input puts two tokens with
  different counts on it. Decided by reachability in the product of the
  token system with itself; exact analysis is NP-hard, and a conservative
  version replaces the other repetitions by `*`. It also yields a witness
  input, useful for tests. It covers the case "a new attempt kills the old
  one". By its definition the AWS pattern is ambiguous (two counts are
  live after `AKIAAKIA`), so the dominance cases are outside it.
- **Bit-vector automata** (`2023-oopsla-leglaunec-bit-vector-automata`):
  a circular array makes the shift constant-time, and an integer holding
  the smallest count at or above `min` makes the range test constant-time
  (1500-1505). Both apply to wide rows. Nothing in it consumes a stretch
  of equal classes in bulk: the `Run` kind is not from the literature read.

### Keeping the construction small

- **Subsumption in derivative engines**
  (`2023-pldi-moseley-derivative-nonbacktracking-matching` 1283-1440;
  `2025-cav-varatalu-regex-decision-procedures-resharp` 58-66): an
  alternative subsumed by another is dropped, and the CAV paper says that
  omitting this gives explosions up to 2^k. This is the idea of section 6's
  subsumption on regex terms instead of NFA states. Moseley notes that in
  automata such checks "would require global analysis": that analysis is
  the simulation preorder. No paper read prunes subsets by simulation
  during determinisation, so this part has precedent in idea only. By the
  printed rewrite rules, the derivative engines would not collapse the AWS
  pattern; the semantic check would.
- **Dead states**
  (`2021-pldi-stanford-symbolic-boolean-derivatives` 1051-1061): for a
  complete build, one backward reachability pass from the accepting states
  marks every state that can never match; they become one dead state,
  which is also a state to skip from.
- **Hyperscan** (`2019-nsdi-wang-hyperscan-fast-multipattern-regex`):
  builds a DFA unless it exceeds 16,384 states, then falls back to a
  bit-parallel NFA (1236-1250): the same cap the CRS curve of section 7
  points to. It decomposes patterns into literals and small automata before
  determinising, which is the known answer for the long alternations that
  exceed our cap; out of scope here.

### Acceleration

- **Skippable states**
  (`2023-arxiv-varatalu-derivative-extended-regex-matching` 229-238): a
  state that changes on only part of the alphabet is searched with a
  vectorised scan for those bytes, in the inner loop and not only at the
  start. This is the `Scan` kind. RE# warns that it loses for large sets
  such as `[a-zA-Z]`.
- **Hyperscan** accelerates cyclic states with a large self-loop set by
  searching for the first one or two exceptional bytes (1540-1545).
- **HyperFlex** (`2025-arxiv-liu-hyperflex-simd-dfa-model`): a hot region
  of at most 63 states stepped with byte permutes over batches of bytes.
  Compatible with a 16-bit id if hot states are numbered low, but it is
  not byte-at-a-time and register operations break its composition. A
  later option at most.

### Not found

Nothing in the collection addresses matching without a cache at small
per-stream state in a many-streams deployment, or minimisation of a
deterministic automaton with registers.

## 15. Soundness: arguments and checks

Done on 2026-12-12, before any implementation, because an unsound variant
is worse than none. Each claim has an argument and, where a mechanical
check was possible without building the variant, a check against the
exact grouped engine with a negative control (the same check applied
where the condition does not hold must find a difference). The checks are
`rethoc-engine/src/grouped_nfa/compiled_control_tests.rs`, which runs with
`cargo test` (the CRS comparison with `--ignored`) on a model of the
construction; they move onto the construction itself in C1b and C5. A bounded check is
evidence, not a proof: inputs up to length 9 over alphabets of 2 to 6
bytes, bounds up to 5.

All three arguments rest on one fact about the exact engine: expanding
its rows gives exactly the NFA's threads (node, count), and threads do not
interact. A frontier matches on a continuation iff one of its threads
does.

### Claim 1: the largest count of a row is enough

*Statement.* For a `{min,}` counter, or a finite counter whose break node
reaches `Match` through splits alone, replacing every row of the scope by
its largest count changes no answer.

*Argument.* Let h map a row to its largest count. `Seed`, `Move`, `Union`
commute with h (the largest count of a union is the larger of the two).
For `{min,}`: every incremented count continues, saturating at `min`, and
the increment breaks iff the largest incremented count is `min`; both are
functions of h. For the finite case: a count at or above `min` breaks, and
the break reaches `Match` in the same closure, after which the stream
never leaves `MATCH`. So in every state before the match all counts of the
scope are below `min`, hence below `max`, hence all continue, and the
largest incremented count is h plus one. In both cases the outcome bits
and the next rows' largest counts are functions of the largest counts, so
h is preserved step by step and the live set and the outcomes agree.

*What the first wording got wrong.* "Leads to `Match` with no assertion in
between" did not exclude a consumed byte. `x[xa]{3}y` (a byte in between)
and `x[xa]{3}$` (an assertion in between) both need two counts.

*Check.* The exact stream was run on every input with its rows projected
to their largest count after every byte, and compared with the plain run
after every byte and at `finish`: ten patterns, among them `x(?:a|aa){3,}y`,
`x[xa]{4}`, `(?:xa|xb)[xab]{4}`, `x[xa]{3,}y[ya]{3}`; no difference, with
the projection removing counts on thousands of inputs in six of them.
Negative control: forced on `x[xa]{3}y`, `x[xa]{3}$` and `x[xa]{2,3}y`,
the same projection changes answers on 304, 264 and 360 inputs.

### Claim 2: a single count

*Statement.* If in no explored transition a row of a scope receives from
two live sources, then no row of that scope ever holds two counts.

*Argument.* Induction on the input. The exploration follows every outcome
the bounds allow, so each concrete step is one of the explored
transitions, with the same live rows. A row with one live source holds
what that source produces: one count from a `Seed`, at most the source's
counts from a `Move`, and at most one continuing count from the `Shift`
of a row with one count. The condition is conservative: two sources that
carry the same count are refused.

*Check.* On nine patterns the analysis was compared with the largest
number of counts seen in any row over all inputs: every scope declared
single never held more than one (`#[0a]{3};`, `x(?:ab){2,3}y`,
`x(?:a|b){2,4}y`, `x(?:ab|cd){2,3}y`, both scopes of `xa{2,5}yb{2,5}z`),
and every scope declared many did hold two or three (`x[xa]{3}y`,
`(?:xa|xb)[xab]{4}`, `x(?:a|aa){2,3}y`, `[ab]{3}c`).

### Claim 3: subsumption

*Statement.* Pruning live sets by the relation S of section 6 changes no
answer, nor the byte at which a match is first reported.

*Argument.* An eligible node carries no count, and its closure is the
same at every boundary. For different nodes with (q, p) in S, by induction
on the continuation: if the thread at q matches at once, so does p; if it
consumes a byte into q', then either p matches at once or p consumes the
same byte into p' with (q', p') in S, and p' equal to q' is the same
thread (its successors are outside every scope or at count zero). So p
matches on every continuation on which q does, and no later. S is
transitive, so every dropped node is simulated by a kept one (the maximal
nodes, lowest number among equals). The pruned set stays a subset of the
unpruned one and covers it, step after step, so it reports a match iff
the unpruned set does, at the same byte.

*Check.* For a counter-free pattern the minimal automaton is canonical, so
soundness is testable exactly: build with and without pruning, minimise
both, compare after numbering states breadth-first. Identical on eleven
hand-picked patterns (assertions, alternations, overlapping prefixes) and
on all 251 counter-free CRS patterns both builds complete under a 65,536
cap. Negative control: with the relation replaced by "everything simulates
everything" the comparison fails. Effect on CRS: 85,588 raw states become
43,282, fewer in 117 patterns; rules 941170, 942380, 951240 and 932231,
which exceed 65,536 raw states unpruned, complete with 13,071, 46,269,
34,482 and 42,171, and their minimal sizes equal those found earlier with
a 1,000,000 cap.

### Claim 4: the smallest count of a row is enough

*Statement.* For a finite counter with `min <= 1`, replacing every row of
the scope by its smallest count changes no answer.

*Argument.* Every incremented count is at least 1, so it breaks: an
increment of a nonempty row always reports a break. A count continues
iff it stays below `max`, so some count continues iff the smallest does,
and the smallest count of what continues is then the smallest plus one.
A seed is the count 0 and a union keeps the smaller of two: both
commute with taking the smallest. So the reports and the smallest counts
of the next rows are functions of the smallest counts.

*Check (claims 1, 2 and 4 as built).* `check_against_rows`: a plan and
the same plan with every register kept as a row go through the same
states on every input, byte by byte and in one chunk, and answer as the
oracle; on the fixed counted patterns, on registers of several words and
on random patterns (537 of 1,883 admitted have a register of one count,
133 of them beside a row). `counted_states_are_the_grouped_rows`: on
unmerged plans each register of one count is the smallest or the largest
count of the grouped stream's row after every byte.
`runs_agree_with_stepping`: a stream fed in one chunk or in random cuts
has the state and the registers of one fed byte by byte. 22 wrong
versions of the rules above and of the runs were tried against these
tests; see the C5 results.

### Argued, not checked

These hold by construction or by a standard argument; nothing short of
the implementation checks them, and the structure test of section 11 is
that check.

- **The table against the exact engine.** A step of the table is `close`
  and `consume` specialised to a live set and an outcome combination. The
  points that needed care are now in section 5: operations depend on the
  outcomes, the `Shift` inputs do not (checked at build time), the
  operations are a simultaneous assignment, and the end flags depend on
  the registers.
- **Outcome table.** By cases on the bounds; a `Shift` of a nonempty row
  has at least one outcome bit set.
- **Previous-byte classes.** By definition no assertion distinguishes two
  bytes of a class, including at a chunk end and at end of input. The
  first probe left those two cases out of the definition.
- **Merge with registers.** Two states with identical operations and
  outcome maps into the same blocks behave alike from equal registers;
  this is a bisimulation.
- **Dead states.** The exploration over-approximates what is reachable,
  so a state it cannot bring to a match cannot match.
- **`Run`.** While the largest count m satisfies m + j < `min`, j steps on
  stretch bytes each take the "continues only" transition back to the
  same state, and their effect is adding j to every count.
