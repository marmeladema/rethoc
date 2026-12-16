# Loops without zero-width laps

Status: proposed, not implemented. Written 2026-12-16 against `21d835a`.
Verification record: [zero-width repeats](verification/zero-width-repeats.md),
with the prototype of sections 4 and 5 and the harnesses that measured it.

## 1. Decision and goal

When the NFA builder makes a loop (`X*`, `X+`, `X{n,}`, or a bounded
`X{n,m}` that it does not unroll and gives a counter) and the body `X` can
match without consuming a byte, it builds an equivalent expression instead,
in which every lap of every loop consumes at least one byte. The NFA then
has no zero-width cycle through that loop.

Why. The shared analysis rejects every zero-width cycle
(`Rejection::ZeroWidthCycle`; [grouped plan](grouped-nfa.md), "Topological
closure schedule": "Other zero-width cycles are excluded too, even if
harmless"). So the grouped NFA, sparse counting and compiled control lose
these patterns, and Tier 2 refuses a counter body that can match empty.
Tier 1 runs them. So in accepted patterns compiled control is not a
superset of Tier 1; this closes that gap, construction limits aside.
Examples that compiled control rejects today, checked with the prototype:

| Pattern | Configuration | Built as | Engines today | With the rewrite |
|---|---|---|---|---|
| `(?:\b\|x)*y` | default | `x*y` | Tier 1 | + grouped, compiled control |
| `(?:^\|a)*b` | default | `a*b` | Tier 1 | + grouped, compiled control |
| `(?:a\|\B)+c` | default | `(?:a+\|\B)c` | Tier 1 | + grouped, compiled control |
| `(?:(?m:^)\|,)*z` | default | `,*z` | Tier 1 | + grouped, compiled control |
| `(?:a?){3,5}b` | counters kept | `a{0,5}b` | NFA only | Tier 2 to 4, grouped, compiled control |
| `(?:\b\|a){2,4}b` | counters kept | `(?:a{2,4}\|a?\ba?)b` | NFA only | Tier 2, Tier 3, grouped, compiled control |

It is a completeness change, not a corpus win: on ET Open (5,410
patterns), the Snort community rules (633) and OWASP CRS (303), no NFA
changes (section 9). The gain is on patterns people and fuzzers can write:
in a grammar of assertions, optional pieces and nested repetitions, 96% of
the zero-width cycle rejections go away in the default configuration and
99% with counters kept (section 9).

Unchanged:

- The shared analysis keeps rejecting zero-width cycles. They still occur:
  a loop over the rewrite budget (section 4.6), a build the guard replaces
  (section 5.4), an HIR built with the rewrite switched off (tests).
- The engines keep their handling of zero-width cycles (Tier 1 epsilon
  cycles, NFA nullable counter bodies, the Tier 3 break path) for the same
  reason, and their tests keep it covered (section 7.1).
- The public API, `RegexConfig`, and every match result.

## 2. Semantics

### 2.1 Spans

A haystack `w` has length `L` and positions `0..=L`. An expression `R`
denotes a set of spans `M_w(R) ⊆ {(i, j) : 0 ≤ i ≤ j ≤ L}`:

- a byte class `C`: `{(i, i+1) : w[i] ∈ C}`; a literal is the
  concatenation of its bytes;
- the empty expression `ε`: `Id = {(i, i)}`;
- an assertion `A`: `{(i, i) : A holds at i in w}`;
- `R|S`: `M(R) ∪ M(S)`;
- `RS`: `M(R);M(S) = {(i, k) : (i, j) ∈ M(R) and (j, k) ∈ M(S) for some j}`;
- `R{n,m}`: `⋃_{n≤k≤m} M(R)^k`, with `M(R)^0 = Id`; `m` may be `∞`.

A haystack matches `R` when `M_w(R)` is not empty (unanchored search; `^`
and `$` are assertions like the others). Two expressions are *equivalent*
when `M_w` is equal for every haystack `w`. That is stronger than matching
the same haystacks: it holds inside every context (section 3.6).

### 2.2 Assertions are position tests

Whether an assertion holds at `i` depends only on `w` and `i`. For the ten
kinds rethoc accepts (`^`, `$`, `(?m:^)`, `(?m:$)`, their CRLF forms, `\b`,
`\B`, `\b{start}`, `\b{end}`), on whether `i` is `0` or `L` and on the bytes
`w[i-1]` and `w[i]`: the shared boundary context of
`grouped_nfa::analysis::reviewed`. So `M_w(A) ⊆ Id`. Every `Look` that
regex-syntax produces is such a test, and the proof uses nothing else about
assertions. A relation `X ⊆ Id` is called a *test*.

### 2.3 Three facts

- **T1.** Tests compose by intersection: `X;Y = Y;X = X ∩ Y`, so `X;X = X`.
- **T2.** A test only removes spans: `X;Q ⊆ Q` and `Q;X ⊆ Q` for every
  relation `Q`. Deleting a test from a composition can only add spans.
- **T3.** Spans go forward: if every span of `Q` advances (`i < j`), so does
  every span of `Q;Q'` and of `Q';Q`.

## 3. Proof

### 3.1 Splitting an expression

Every `M(R)` splits into `Z_R = M(R) ∩ Id`, a test, and `P_R = M(R) \ Id`,
whose spans all advance. Syntactic forms `z(R)` and `p(R)`, where *none*
denotes the empty set (dropped from an alternation, and making a
concatenation none):

| `R` | `z(R)` | `p(R)` |
|---|---|---|
| `R` has no zero-width path | none | `R` |
| class, non-empty literal | none | `R` |
| `ε`, assertion | `R` | none |
| `R1\|R2` | `z(R1)\|z(R2)` | `p(R1)\|p(R2)` |
| `R1 R2` | `z(R1) z(R2)` | `p(R1) R2 \| z(R1) p(R2)` |
| `S{n,m}` | `ε` if `n = 0`, else `z(S)` | `S{max(n,1),m}` (none if `m = 0`), when `z(S)` is none |

A *zero-width path* is a path through the expression that crosses no class
and no literal: `ε`, an assertion, any alternative of an alternation, all
parts of a concatenation, and a repetition with `n = 0` or whose body has
one. For a concatenation of `k` parts,
`p(R1…Rk) = ⋃_i z(R1)…z(R_{i-1}) p(R_i) R_{i+1}…R_k`, stopping after the
first part whose `z` is none.

**Lemma 1.** `M(z(R)) = Z_R` and `M(p(R)) = P_R` on every haystack,
provided that every repetition whose `p` is taken has a body without a
zero-width path.

*Proof*, by induction on `R`. Classes and literals only advance; `ε` and
assertions are tests (2.2). Alternation: `∩ Id` and `\ Id` distribute over
`∪`. Concatenation: `M(R1 R2) = (Z1 ∪ P1);(Z2 ∪ P2) = Z1;Z2 ∪ Z1;P2 ∪
P1;M(R2)`; the first term is a test (T1), the other two advance (T3).
Repetition whose body has no zero-width path: by induction `M(S) = P_S`
advances, so `P_S^0 = Id` and `P_S^k` advances for `k ≥ 1` (T3); the
zero-width part is `Id` when `n = 0` and empty otherwise, and the rest is
`⋃_{max(n,1)≤k≤m} P_S^k`. The `z` rule of a repetition also holds when `S`
has zero-width spans: `(i, i) ∈ M(S)^k` needs every factor to be
zero-width, so it lies in `Z_S^k = Z_S` for `k ≥ 1` (T1). First row: by the
rules, `z(R)` is none exactly when `R` has no zero-width path, and then
`M(R) = P_R`. ∎

Two syntactic facts follow from the rules: `p(R)` has no zero-width path,
and `z(R)` contains no class, no literal and no repetition.

### 3.2 Repetitions

**Theorem 2.** For every `S`, with `Z = Z_S` and `P = P_S`, and
`n ≤ m` (`m ≥ 1`, possibly `∞`):

```text
M(S{n,m}) = ⋃_{n≤k≤m} P^k  ∪  T_n,        T_n = ⋃_{a+b<n} P^a;Z;P^b   (T_0 = ∅)
```

*Proof.* `M(S)^k = (Z ∪ P)^k` is the union, over the words `u` of length
`k` over `{Z, P}`, of the composition of `u`. Let `u` have `j` letters `P`.

- `⊆`: if `j ≥ n`, delete every `Z` (T2): `u ⊆ P^j` with `n ≤ j ≤ k ≤ m`.
  If `j < n ≤ k`, `u` has a `Z`; let `a` be the number of `P` before the
  first `Z` and delete the other `Z` (T2): `u ⊆ P^a;Z;P^b` with
  `a + b = j < n`.
- `⊇`: `P^k`, for `n ≤ k ≤ m`, is the word of `k` letters `P`. For
  `a + b < n`, the word `P^a Z^c P^b` with `c = n - a - b ≥ 1` has length
  `n`, so it is in `M(S{n,m})`, and it equals `P^a;Z;P^b` because
  `Z^c = Z` (T1). ∎

In words: a lap that consumes nothing adds no byte, and testing a position
again tests nothing new. So any run of the loop is equivalent to its
consuming laps plus at most one test, and the test is only needed when the
consuming laps alone are fewer than the minimum.

### 3.3 Consequences

| Written | Equivalent |
|---|---|
| `S?` | `P?` |
| `S*` | `P*` |
| `S{0,m}` | `P{0,m}` |
| `S+` | `P+ \| Z` |
| `S{1,m}` | `P{1,m} \| Z` |
| `S{n,m}`, `n ≥ 2` | `P{n,m} \| T_n` |
| `S{n,}`, `n ≥ 2` | `P{n,} \| P{0,n-1} Z P{0,n-1}` |

`T_n` is written as the union `⋃_{a=0}^{n-1} P{a} Z P{0,n-1-a}`
(`n` alternatives), or in the short form of 3.4 when that is valid.

Special cases:

- `P` none (the body only matches without consuming): `S{0,m} = ε` and
  `S{n,m} = Z` for `n ≥ 1`. regex-syntax already caps such repetitions at
  one lap, and `hir_optimize` drops the no-ops.
- `Z` holds everywhere (`Z = Id`: some path of `z(S)` crosses no assertion,
  which `hir_optimize::matches_empty_everywhere` detects; `S = a?` for
  example). Then `P^a;Z;P^b = P^{a+b}` and `S{n,m} = P{0,m}`:
  `(a?){3,5} = a{0,5}`.
- `m = 0`: `S{0,0} = ε` (regex-syntax does it).

### 3.4 The short form

`T'_n = P{0,n-1} Z P{0,n-1} = ⋃_{a,b≤n-1} P^a;Z;P^b` contains `T_n`. Its
extra terms have `n ≤ a + b ≤ 2n - 2`, and each lies in `P^{a+b}` (T2),
which is part of `⋃_{n≤k≤m} P^k` when `a + b ≤ m`. So `P{n,m} | T'_n` is
equivalent to `S{n,m}` when `m` is unbounded or `m ≥ 2n - 2`: always for
`n = 2`. Otherwise it can match more: anchored, `(?:\b|[a ]){3}` does not
match `aa a`, but `[a ]{3}|[a ]{0,2}\b[a ]{0,2}` does (two laps on each
side of the `\b` before the space). The checks of section 9 include this
counterexample.

### 3.5 Bottom-up, and the counts

The rules for `p` need repetition bodies without zero-width paths, so a
loop's body is rewritten first, its own loops included, and only then split.
In the result:

- every repetition has a body without a zero-width path: the new ones repeat
  `p(body)` (3.1), `z(body)` holds no repetition, and the copied parts of the
  body were rewritten before;
- no count exceeds the original: `P{n,m}` keeps `n` and `m`, and `T_n` uses
  `n - 1` and `a < n`. `check_repetition` accepts every count it already
  accepted.

### 3.6 The whole pattern, every haystack, every chunking

`M_w` of an expression is built from `M_w` of its parts, so replacing a part
by an equivalent one leaves `M_w` of the whole pattern unchanged, for every
`w`. The identities of 3.2 to 3.4 hold on every haystack, with assertions
evaluated on the whole haystack (2.2), so they hold inside every context:
the rewritten pattern matches exactly the haystacks the original matches.
Chunking is a property of the engines, not of the pattern: nothing to prove.

### 3.7 No zero-width cycle

An NFA cycle comes from the back edge of a loop (`RepeatZeroPlus`,
`RepeatOnePlus`, a counter loop), which returns to the body's entry. A cycle
through non-consuming states only (the graph the shared analysis sorts)
needs a path through the body that consumes nothing: a zero-width path of
the body. An unrolled repetition is acyclic. Counter `{0,max}` lowered as
`(body{1,max})?`, `decompose_unbounded`'s `X{n-1}X+` and merged repetitions
all keep the body. So a rewritten loop adds no zero-width cycle. Like the
analysis, this is syntactic: an assertion counts as passable.

### 3.8 What is not kept

The set of spans is kept, not the preference between spans (leftmost-first
order of alternatives, greedy or lazy laps): `(?:\b|a)*` and `a*` prefer
differently in a backtracking engine. rethoc reports whether there is a
match, which depends only on the set. The greedy flag is copied anyway.

### 3.9 Rejected alternatives

- **Cutting NFA edges.** In `(?:(?:a|)\b)*` the `\b` state is reached on the
  zero-width lap and after `a`; dropping the back edge from it drops the
  `a\b` laps too. The rewrite duplicates what each path needs: `(?:a\b)*`.
- **`*` as `{0,N}`**, `N` the largest count. Not equivalent (`a*` and
  `a{0,3}` on `aaaa`); `P* = P{0,N}` only on haystacks of at most `N` bytes.
  Not needed: Theorem 2 covers unbounded loops directly.
- **Rewriting the pattern in `hir_optimize`.** Equally exact, but it also
  rewrites bounded repetitions that the builder unrolls (no loop) and
  changes how they unroll. In the reference fuzz, 12 of 3,000 rewritten
  patterns lost Tier 1 (short form), and 10 lost Tier 1 and 1 lost Tier 2
  (union form). `(?:(?:a(?:(?m:$)|$)$)*){4,5}` became
  `(?:(?:a(?:(?m:$)|\z)\z)+){0,5}`: its `{0,5}` pays four more optional
  splits than `{4,5}` and no longer fits the unroll limit. It also rewrote
  three corpus patterns (`?` over a body that can match empty) for nothing.
  Rewriting where the builder makes a loop changes no corpus NFA.

## 4. Algorithm

One crate-private module, e.g. `rethoc-engine/src/zero_width.rs`, with one
entry point:

```rust
/// `sub{min,max}` without zero-width laps: an equivalent expression whose
/// repetition bodies all consume a byte on every path.  None when `sub` has
/// no zero-width path (nothing to do) or when the result exceeds the budget.
pub(crate) fn loop_without_zero_width_laps(
    sub: &Hir,
    min: u32,
    max: Option<u32>,
    greedy: bool,
) -> Option<Hir>
```

The prototype (`prototype.patch` in the record) implements it in about 250
lines.

### 4.1 `has_zero_width_path`

`Empty`, `Look`: true. `Literal`: only if empty. `Class`: false (an empty
class never matches and has no zero-width path). `Capture`: its sub.
`Concat`: all parts. `Alternation`: any. `Repetition`: `min == 0` or its
sub. This is exactly "`z` is not none". Do not use
`properties().minimum_len() == Some(0)`: regex-syntax gives `None` for a
repetition of a never-matching class even with `min == 0`, which has a
zero-width path in the NFA.

### 4.2 `z` and `p`

The table of 3.1, with the first row checked first in `p`: a part without a
zero-width path is its own `p`. Without that shortcut a consuming
concatenation is split for nothing (`(?:\b{end}|b) ` into
`b |\b{end} `), and the copies cost unroll budget.

### 4.3 `rewrite`

Bottom-up over the body: a repetition whose rewritten body has a zero-width
path becomes `repeat(body, n, m)`; other nodes are rebuilt from their
rewritten children; a sub-tree holding no such repetition is copied as is.
Captures are dropped (`hir_optimize` has already stripped them, and the
engine ignores them).

### 4.4 `repeat(body, n, m)`

With `zb = z(body)` and `pb = p(body)`:

- `zb` holds everywhere: `pb{0,m}`, or `ε` when `pb` is none;
- otherwise the alternation of `pb{n,m}` (or `ε` when `pb` is none and
  `n = 0`) and, for `n ≥ 1`:
  - `zb` when `pb` is none or `n = 1`;
  - `pb{0,n-1} zb pb{0,n-1}` when `m` is unbounded or `m ≥ 2n - 2`;
  - else the `n` alternatives `pb{a} zb pb{0,n-1-a}`.

Build with regex-syntax's smart constructors (`Hir::concat`,
`Hir::alternation`, `Hir::repetition`): they flatten, merge literals, turn
`X{1}` into `X` and `X{0}` into `ε`. Copy the greedy flag. `debug_assert!`
the invariant of 3.5 on the result.

### 4.5 Termination

The builder hands the result back to `hir2postfix` (section 5), which meets
its repetitions again; their bodies have no zero-width path, so
`loop_without_zero_width_laps` returns `None` at its first check.

### 4.6 Size and budget

The rewrite can grow a pattern in three ways:

1. **Splitting a concatenation** copies its tail once per part in front
   that can match empty: `(?:\b|a)(?:\b|b)(?:\b|c)` gives
   `a(?:\b|b)(?:\b|c) | \b b(?:\b|c) | \b\b c`, quadratic in the number of
   such parts.
2. **Counts `n ≥ 2` copy `P`:** three copies in the short form, `2n + 1` in
   the union form (exact counts `{n}` with `n ≥ 3` take the union).
3. **Nesting multiplies:** an outer loop copies a body that is already a
   rewrite, about three copies per level. Worst cases of the reference fuzz
   without a budget: `(?:(?:(?:\b{start}a){0,3}){3,4}){4,5}`, 6 to 163 HIR
   nodes; `(?:(?:(?:(?m:$)|(?m:^)|)(?:^|(?m:^))(?:b){0,}){3,}){3,4}`, 12 to
   419.

`*`, `?` and `{0,m}` keep one copy of `P`, and `+` and `{1,m}` only add `Z`,
so most rewrites shrink (median node ratio 0.87 in the reference fuzz).

Rule: every node the rewrite creates or copies is charged, including the
intermediate `z` and `p`; the budget is `8 × (nodes of sub + 1) + 64`; when
it runs out the function returns `None` and the loop is built as written
(exact; the analysis rejects it as today). A copied sub-tree is counted only
up to the remaining budget, so the work is bounded by the budget, not by
the copy. The prototype calls `has_zero_width_path` recursively from `p` and
`rewrite`, `O(depth × size)` under regex-syntax's nest limit (250); compute
it once per node in the implementation.

Measured on 3,000 grammar patterns, with the guard of 5.4 (record):

| Budget | Zero-width rejections left, default | Left, counters kept | NFA state bytes of changed patterns, default / counters kept | Tier 1 lost without the guard |
|---|---|---|---|---|
| `4n + 32` | 35 of 373 | 22 of 474 | +5% / +13% | 0 |
| `8n + 64` | 11 of 373 | 3 of 474 | +20% / +26% | 0 |
| `16n + 128` | 2 of 373 | 0 of 474 | +30% / +34% | 1 |
| none | 1 of 373 | 0 of 474 | +32% / +35% | 1 |

(`n` is the number of nodes of `sub` plus one. Without a budget, the one
rejection left is the build the guard kept without the rewrite.)

`8n + 64` is the choice: at 20,000 patterns it leaves 4% of the rejections
in the default configuration and 0.8% with counters kept.

## 5. Where it runs

Line numbers are those of `21d835a`.

### 5.1 Unbounded loops

`hir2postfix`, `HirKind::Repetition` branch (`lib.rs:2616`), after
`check_repetition` and before `decompose_unbounded`: if `max` is unbounded
and `loop_without_zero_width_laps` returns `Some(rw)`, mark the build as
rewritten and return `self.hir2postfix(&rw)`. `?` and every bounded
repetition go on as today.

### 5.2 Counters

`emit_repetition` (`lib.rs:2671`) and `emit_bounded_repetition`
(`lib.rs:2379`, used for runs merged by `merge_repetitions`), after both
`try_unroll` attempts failed and before the two counter branches: if
`Some(rw)` for `(sub, min, Some(max))`, mark the build and
`self.hir2postfix(&rw)`. `min` and `max` are the counts the function
received (merged ones included). An unrolled repetition makes no loop and is
left alone; the loops inside its copies are handled when each copy is
emitted. Both functions must be hooked and both must mark the build: the
prototype first marked only one, and the guard of 5.4 missed 3 of 9 cases.

### 5.3 Estimate

`estimate_nfa_states` (`lib.rs:2153`, repetition branch at `2183`) estimates
an unbounded loop with a zero-width path by its rewrite, when the rewrite is
on and within budget. A bounded repetition keeps its "as if unrolled"
estimate, which is what the builder does when it unrolls. This keeps
`run_match_test`'s check that the estimate equals the state count of a
Tier 1 pattern (`lib.rs:6020`): without it `^a{2,5}(?:b|\b|\B)*$` estimates
13 for 9 states; with it they agree. `try_unroll` then sees the size of the
body it will actually emit.

### 5.4 Guard

With the `8n + 64` budget and no guard, 12 of 20,000 grammar patterns lost
Tier 1 in the default configuration: a rewritten loop's new bounded pieces
no longer fit the unroll limit and became counters. In
`(?:(?:(?:(?:$|$|b)){2,}){2,4})+`, rewriting the outer `+` rewrites the
`{2,4}` inside it into `P{2,4} | P? \z P?`, with `P` built from the
rewritten `{2,}` (`b{2,} | b\zb? | \zb`); that `P{2,4}` no longer unrolls.
Most of these patterns have a `{n,}`, `n ≥ 2`, inside the loop.

Rule, in `RegexBuilder::build` (`lib.rs:3007`): build; if the build rewrote a
loop and then has a counter, or failed, build again with the rewrite off.
Keep the second build if it has no counter, or if only it succeeded;
otherwise keep the first. At most two builds, both deterministic; a pattern
without a rewritten loop is built once. The second build also covers errors
a rewrite could add (`TooManyCounters`: the union form can add up to `2n`
counters against `MAX_COUNTERS = 256`; `PatternTooComplex`). The fuzz
measures no new compile error with or without the guard.

### 5.5 Switch

A crate-private field on `RegexBuilder` (rewrite on by default), read by
5.1 to 5.3, set off by the guard's second build and by tests (7.1). No
`RegexConfig` field: the rewrite changes no result, only which engines are
eligible. The prototype uses a global `AtomicBool` for its harnesses
instead: do not copy that.

### 5.6 Limits

Counts as in 3.5; node budget as in 4.6; `MAX_COUNTERS` and
`PatternTooComplex` through the guard. The grouped and compiled-control
construction limits are unchanged and apply to the rewritten NFA.

## 6. Prototype

`plans/verification/zero-width-repeats/prototype.patch`, against `21d835a`:
`zero_width.rs`, the hooks of 5.1 and 5.2, the estimate of 5.3, the guard of
5.4, and `matches_empty_everywhere` made `pub(crate)`. Prototype-only parts
not to copy: the public `ZERO_WIDTH_REWRITE` toggle (5.5), the `ZW_MUL` and
`ZW_ADD` environment variables (budget sweep), the recursive
`has_zero_width_path` calls (4.6), the `PROTOTYPE` comments.

## 7. Tests

### 7.1 Existing tests that change

With the prototype, `cargo test --release -p rethoc-engine --lib` passes
1,134 tests and fails 16, all listed here. No match result changed in any of
them: the match-table tests check matching before the pinned sizes, and the
five that stop at their declared tier pass their matching once that check is
softened (record).

| Test | Why it fails | Change |
|---|---|---|
| `dfa::tier1::assertion_tests::generated_loop_retains_a_compiled_epsilon_cycle` (`dfa/tier1/assertion_tests.rs:162`) | asserts the generated loop keeps an epsilon cycle (`(?:\b(?m:^)\|a)*.(?m:^)\b`) | build with the rewrite off: it covers Tier 1's cycle handling |
| `grouped_nfa::assertion_tests::gate_assertion_only_counted_body` (`assertion_tests.rs:313`) | `(?:\b\|a){2,3}` with counters is admitted | keep the rejection with the rewrite off; add the admitted rewrite |
| `grouped_nfa::compiled_tests::a_grouped_rejection_is_reported` (`compiled_tests.rs:1978`) | `(?:a?){3}b` is now `a{0,3}b`, admitted | rewrite off, or another grouped rejection (`NestedCounter`) |
| `grouped_nfa::sparse::tests::rejects_outside_the_admitted_class` (`sparse_tests.rs:475`) | `(a?){2,5}z`, `(?:\b\|a){2,3}` admitted | rewrite off for the zero-width cases |
| `grouped_nfa::tests::rejects_outside_the_admitted_class` (`tests.rs:170`) | `x(a?){2,5}z`, `(?:a?){2,3}b`, `(?:\b\|a){2,3}` admitted | same |
| `tests::test_decompose_unbounded_is_the_written_decomposition` (`lib.rs:16934`) | `(?:e\|){2,}d` is rewritten (to `e*d`) before it is decomposed; the written `(?:e\|)(?:e\|)+d` gives another NFA | compare with the rewrite off, or skip bodies with a zero-width path |
| `test_epsilon_cycle_assert_oom`, `test_min_zero_inside_one_plus`, `test_nfa_unbounded_nullable_counter_body`, `test_tier3_break_path_epsilon_cycle`, `test_tier3_break_deferred_or_semantics` (match tables) | pinned memory sizes shrink (`^a{2,5}(?:b\|\b\|\B)*$`: 1,252 to 1,116 bytes) | update the sizes |
| `test_nfa_nullable_counter_body_kept_counter`, `test_nfa_nullable_counter_body_then_counter`, `test_nfa_nullable_nested_counter_body`, `test_nfa_unbounded_nested_nullable_counter_bodies`, `test_nfa_unbounded_nullable_counter_body_kept_counter` (match tables) | declared lowest tier 0, now 1 to 3 (`(e?){40}d` runs on Tier 2) | update tiers and sizes; two sizes grow about 4× (`((e*\|[y])){9,41}d{4,47}`: 1,204 to 4,718 bytes) because the patterns become eligible for engines that build their own tables; NFA state bytes are equal |

Every test that pins a zero-width cycle exists to cover an engine's handling
of one. That handling stays reachable (4.6, 5.4), so keep those tests on a
build with the rewrite off instead of deleting them, and add the rewritten
case next to them. Give `run_match_test` a fourth pass (`lib.rs:5985`;
today: as declared, unrolling off, unrolling and merging off) that builds
with the rewrite off, so the match tables keep exercising cycle handling.

### 7.2 New unit tests (`zero_width.rs`)

- The identities of the record (section 9) as pairs: the rewrite of the
  written repetition equals the parse of the expected form, and both agree
  with the regex crate on `hir_optimize::tests::small_haystacks` inside
  contexts (`^`, `\b`, `a`, ` ` before; `$`, `\b`, `a` after).
- The invariant of 3.5 on results; no count above the original; the `p`
  shortcut (`(?:\b{end}|b) ` is not split).
- Budget: `(?:\b|a){40}` (union form, 40 alternatives) returns `None`, and
  with counters kept is still rejected as a zero-width cycle.
- Termination: rewriting a result again returns `None`.

### 7.3 Matching

`hir_optimize::tests::rewritten_zero_width_patterns` and
`test_zero_width_rewrites_on_every_engine` (`lib.rs:17195`) already run
every engine on a grammar of zero-width patterns; add nested loops over
bodies that can match empty, and contexts. Or port the record's grammar as a
fixed-seed test: a few hundred patterns, every engine against the regex
crate, whole and split in two. Skip Tier 3 as existing tests do
(`Tier3Known`) and the Tier 4 case of section 10 until it is fixed.

### 7.4 No engine lost

A test that builds a fixed set of grammar patterns with the rewrite on and
off, in the default configuration and with counters kept, and asserts that
no engine eligible with the rewrite off is lost with it on, and that no
build fails that did not fail before.

### 7.5 Wider checks

- Corpus reports (`et_report`, `snort_report`, `crs_report`): unchanged.
- `rethoc check fuzz` and `sweep` batches with `--compiled-control` and
  `--unroll-limit 0`, scoped to what the change reaches.
- Performance: compile path only, matching hot paths untouched; no
  Callgrind gate unless the implementation touches `dfa/` or the grouped
  matchers. Patterns without such loops pay one `has_zero_width_path` walk
  per loop.

## 8. Acceptance criteria

1. Every engine agrees with the regex crate on the grammar batch (7.3),
   whole and split, Tier 3 aside.
2. With the rewrite on, a zero-width cycle rejection only remains for a loop
   over budget or a build the guard replaced.
3. No engine lost and no new compile error (7.4), on the grammar batch and
   on the corpora.
4. Corpora unchanged: no NFA, admission, eligibility or auto-selection
   change on ET Open, Snort, CRS.
5. The tests of 7.1 updated as described, with cycle handling still covered
   by builds with the rewrite off.
6. The Tier 4 bug of section 10 fixed first or in the same change: the
   rewrite makes Tier 4 the automatic choice for more patterns it gets
   wrong.

## 9. Evidence

Details, reproduction and raw outputs: [the record](verification/zero-width-repeats.md).

- **Identities against the regex crate:** every input up to 6 bytes over
  `a b _ space \n` (19,531), in 42 contexts. 12 star and plus identities and
  15 counted ones equal; 9 deliberately wrong variants differ (among them
  the short form with `m < 2n - 2`, `*` as `{0,3}`, dropping `Z` from `+`).
- **Reference rewrite of the HIR:** 3,000 rewritten grammar patterns per
  form, each equal to its original in 20 contexts on 3,906 haystacks; the
  invariant holds; with counters kept, 1,110 (short form) and 1,146 (union
  form) zero-width cycle rejections go to 0; compiled control agrees with
  the regex crate on 2,650 and 2,610 of them.
- **Prototype in the builder, A/B with the rewrite off:** 20,000 grammar
  patterns (two seeds), in the default configuration, with counters kept,
  and with counters kept and `decompose_unbounded`. Tier 0 of every changed
  build agrees with the regex crate on every haystack up to 5 bytes, whole
  and split in two (about 296 million runs of the other engines). Zero-width
  cycle rejections: 2,558 to 102 (default), 3,217 to 25 (counters kept),
  3,363 to 39 (decomposed). No new compile error. No engine lost with the
  guard (12 Tier 1 losses without it). Engines gained, default
  configuration: grouped 4,952, compiled control 2,476, Tier 1 483. NFA
  state bytes over the changed patterns: +25% (default), +28% (counters
  kept).
- **Corpora with the prototype:** ET Open, Snort, CRS: no NFA changes in
  either configuration, no engine or error change.
- **Existing tests:** section 7.1.

## 10. Pre-existing engine bugs found

The fuzz checks every eligible engine, so it found engine bugs that do not
come from the rewrite: on the same changed build, tier 0 (the NFA
simulation) gives the right answer and the engine does not. They are to be
fixed separately; the Tier 4 one before or with this change (section 8).

**Tier 4: `$` followed by a start assertion, on the empty haystack.** With
`max_unroll_states: 0`, Tier 4 answers false for `b{0,2}$^` on `""` (the
regex crate: true). Same for `b{0,2}\z\A` and `b{0,2}$(?m:^)`; `b{0,2}^`,
`b{0,2}$` and `b{0,2}$$` are right. In the default configuration, Tier 4 is
wrong for `b{0,50}$^` on `""` too. Without any rewrite, the automatic
selection picks Tier 4 for `(?:b{1,3}){0,3}$^` with counters kept and the
default matcher answers false on `""`. With the rewrite, 2 grammar patterns
(with counters kept, with and without `decompose_unbounded`) move from the
NFA to Tier 4 and inherit the bug:
`(?:(?:(?:b|^)){0,3}){3,3}(?:$(?m:^)){1,3}(?:^|b)` and
`(?:(?:(?: ^|(?:a){1,3})|(?:[a ]|$^))){2,3}` on `""`.

**Tier 3, never selected automatically, known broken.** With counters kept,
`b{0,2}$^` and `b{1,3}$^` match `b` (false positive). Counting each pattern
once per configuration, the grammar fuzz found 126 cases where Tier 3
becomes eligible with the rewrite and is wrong, 17 where it is wrong with or
without the rewrite, and 2 where it was right before the NFA changed, with
tier 0 right after. Both false positives and
false negatives, mostly around start assertions after consumption
(`b(?m:^)`) or `$` followed by `^`. Examples are in the record.

## 11. Risks

- Rare zero-width cycles remain by design (budget, guard).
- Larger NFAs for rewritten patterns (+25% to +28% state bytes in the
  fuzz); construction limits still apply.
- The estimate and the builder must use the same function and switch, or
  the Tier 1 estimate check and `try_unroll` drift.
- Tier 3 becomes eligible for more patterns it gets wrong; it is never
  selected automatically.
- A second build for patterns whose rewritten loops end with a counter.

## 12. Implementation steps

1. Fix the Tier 4 bug of section 10 (separate change, before or with this
   one), with the repros there as tests.
2. Add `zero_width.rs` and its unit tests (7.2).
3. Add the builder switch (5.5), the hooks (5.1, 5.2), the estimate (5.3)
   and the guard (5.4).
4. Update the tests of 7.1; add 7.3 and 7.4.
5. Corpus reports and CLI batches (7.5).
6. Documentation: the `hir_optimize` module comment (its `(?:\b|a)*x`
   example stays true), `Rejection::ZeroWidthCycle` and the Tier 2
   zero-width counter body comment (now only reached by fallbacks), and the
   grouped and compiled-control plans' notes on zero-width cycles.
