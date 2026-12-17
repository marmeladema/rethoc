# Loops without zero-width laps

Status: step 1 (section 4) implemented; the decision of section 5 is
open. Written 2026-12-16 against `21d835a`. Section 5 decides about the
loops step 1 leaves: reject them at engine level, or implement the full
rule of sections 6 to 11. The Tier 4 bug of section 12 is still open: it
was not made a blocker for step 1.
Verification record: [zero-width repeats](verification/zero-width-repeats.md),
with both prototypes and the harnesses that measured them.

## 1. Decision and goal

A loop whose body can match without consuming a byte (`(?:\b|x)*`) has a
zero-width cycle in the NFA. The shared analysis rejects every zero-width
cycle (`Rejection::ZeroWidthCycle`; [grouped plan](grouped-nfa.md),
"Topological closure schedule": "Other zero-width cycles are excluded too,
even if harmless"). So the grouped NFA, sparse counting and compiled
control lose these patterns, and Tier 2 refuses a counter body that can
match empty. Tier 1 runs them. So in accepted patterns compiled control is
not a superset of Tier 1.

Such loops are rare in real rules: ET Open (5,410 patterns), the Snort
community rules (633) and OWASP CRS (303) have none (record, step 2: the
only repetitions there over a body that can match empty are three `?`,
which make no loop). Patterns that people and fuzzers write do, and
their zero-width laps are redundant: `(?:\b|x)*` matches what `x*`
matches (section 3). The plan goes in two steps:

1. **Step 1, the small rule** (section 4), in `hir_optimize`. An unbounded
   loop (`*`, `+`, `{n,}`) whose body is an alternation of branches that
   consume, branches that only match the empty string, and `X{0,k}`
   branches becomes a loop over the consuming part, with the zero-width
   part moved out of the loop or dropped. Exact, copies nothing, never
   makes the pattern costlier to unroll: no budget, no guard, no switch.
   In the grammar fuzz it removes 41% of the zero-width cycle rejections
   in the default configuration and 25% with counters kept, and loses no
   engine.
2. **Decision** (section 5) on what step 1 leaves: bounded loops, lower
   bounds of 2 or more with assertions, bodies that are sequences.
   **Option A:** reject them at engine level, as today. **Option B:** the
   full rule (sections 6 to 11), in the NFA builder where it makes the
   loop, with a node budget and a guard: it removes 96% of the rejections
   in the default configuration and 99% with counters kept. The
   recommendation is A.

Both needed the Tier 4 bug of section 12 fixed first: both let the
automatic selection pick Tier 4 for more patterns it got wrong. It is fixed
(Bug 83).

Examples, checked with the prototypes (record):

| Pattern | Configuration | Engines today | After step 1 | With the full rule |
|---|---|---|---|---|
| `(?:\b\|x)*y` | default | Tier 1 | `x*y`: + grouped, compiled control | as step 1 |
| `(?:^\|a)*b` | default | Tier 1 | `a*b`: + grouped, compiled control | as step 1 |
| `(?:a\|\B)+c` | default | Tier 1 | `(?:a+\|\B)c`: + grouped, compiled control | as step 1 |
| `(?:(?m:^)\|,)*z` | default | Tier 1 | `,*z`: + grouped, compiled control | as step 1 |
| `(?:a?){2,}b` | counters kept | NFA only | `a*b`: Tier 1, grouped, compiled control | as step 1 |
| `(?:a?){3,5}b` | counters kept | NFA only | unchanged | `a{0,5}b`: Tier 2 to 4, grouped, compiled control |
| `(?:\b\|a){2,4}b` | counters kept | NFA only | unchanged | `(?:a{2,4}\|a?\ba?)b`: Tier 2, Tier 3, grouped, compiled control |
| `(?:a?\b)*c` | default | Tier 1 | unchanged; `(?:a\b)*c` since guarded laps (4.5) | `(?:a\b)*c`: + grouped, compiled control |

Unchanged by either:

- The shared analysis keeps rejecting zero-width cycles, and the engines
  keep their handling of them (Tier 1 epsilon cycles, NFA nullable counter
  bodies, the Tier 3 break path). After step 1 they come from the shapes of
  4.5; after the full rule from a loop over its budget or a build its guard
  replaces. Their tests keep that handling covered (4.6, 9.1).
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
side of the `\b` before the space). The checks of section 11 include this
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
- **The full rewrite in `hir_optimize`.** Equally exact, but it also
  rewrites bounded repetitions that the builder unrolls (no loop) and
  changes how they unroll. In the reference fuzz, 12 of 3,000 rewritten
  patterns lost Tier 1 (short form), and 10 lost Tier 1 and 1 lost Tier 2
  (union form). `(?:(?:a(?:(?m:$)|$)$)*){4,5}` became
  `(?:(?:a(?:(?m:$)|\z)\z)+){0,5}`: its `{0,5}` pays four more optional
  splits than `{4,5}` and no longer fits the unroll limit. It also rewrote
  three corpus patterns (`?` over a body that can match empty) for nothing.
  Rewriting where the builder makes a loop changes no corpus NFA. Step 1
  stays in `hir_optimize` because it only rewrites unbounded loops, which
  the builder never unrolls (4.3).
- **Step 1 on bounded loops.** A first prototype of step 1 also rewrote
  `S{0,m}` to `P{0,m}` and `S{1,m}` to `P{1,m} | Z`. Exact, and the
  grammar fuzz found no engine lost, but it can lose Tier 1 in two ways.
  The estimate can grow: a branch `X*` with a multi-byte `X` costs as much
  as the `X+` that replaces it, and lowering `{1,m}` to `{0,m}` adds a
  split: in `(?:(?:abc)*|efghi){1,3}x` the repetition estimates 32 states,
  within the default unroll limit of 32, and `(?:(?:abc)+|efghi){0,3}`
  estimates 33 and becomes a counter. And bodies can become equal and
  merge: `a{0,30}(?:\b|a){0,5}x` becomes `a{0,30}a{0,5}x`, merged into
  `a{0,35}`, a counter. Whether a bounded repetition is unrolled (no loop,
  no cycle) or gets a counter is only known in the builder (7.2).

## 4. Step 1: the small rule

### 4.1 Rule

The rule applies in `hir_optimize` to a repetition `S{n,}` with no upper
bound (`*`, `+`, `{n,}`) whose body has a zero-width path (4.4), once the
body is optimized. The branches of `S` are its alternatives if it is an
alternation, else `S` itself. Each branch must be one of:

- *zero-width*: it only matches the empty string (`is_zero_width`:
  `maximum_len() == Some(0)`; assertions, `ε`, and their concatenations
  and alternations). It goes to `Z`.
- *consuming*: it has no zero-width path. It goes to `P`.
- `X{0,k}`, `k` bounded or not, with a consuming `X`. `X{1,k}` goes to `P`
  and `ε` to `Z`.

If a branch is none of these, the repetition is left as written.
Otherwise, with `Z` and `P` the alternations of their branches:

| Lower bound `n` | `Z` holds everywhere | Result |
|---|---|---|
| any | yes | `P*` (`ε` without `P`) |
| 0 | no | `P*` |
| 1 | no | `P+ \| Z` (`Z` without `P`) |
| 2 or more | no | left as written |

"`Z` holds everywhere" is `matches_empty_everywhere(Z)`: some branch of
`Z` crosses no assertion (an `ε` branch, or the `ε` of an `X{0,k}`). It is
syntactic: `\b|\B` holds everywhere but is not detected, and
`(?:\b|\B|a)+` becomes `(?:a+|\b|\B)`, still exact.

Build the result with `collapse_repetition`, so nested quantifiers still
collapse (`(?:(?:ab)+)*` to `(?:ab)*`); copy the greedy flag. `P+ | Z`
needs no deduplication: the branches of `Z` are distinct branches of the
optimized body, and none equals `P+`, which consumes. An enclosing
alternation takes its branches into its chain like any other.

| Written | Step 1 |
|---|---|
| `(?:\b\|a)*` | `a*` |
| `(?:$\|a\|b)*` | `(?:a\|b)*` |
| `(?:\B\|a)+` | `(?:a+\|\B)` |
| `(?:\b\|a{0,2}\|b)+` | `(?:a{1,2}\|b)*` |
| `(?:\B\|(?:ab)*)+` | `(?:ab)*` |
| `(?:a{0,2})+` | `(?:a{1,2})*` |
| `(?:a?){2,}`, `(?:e\|){2,}` | `a*`, `e*` |
| `(?:e*\|y){40,}` | `(?:e+\|y)*` |
| `(?:\b\|a){2,}`, `(?:a?\b)+`, `(?:\b\|a){1,5}` | unchanged |

Implemented (2026-12-17) with `X` in `P` for `X{0,k}`, and for a consuming
branch `X{1,k}`, instead of `X{1,k}`: in a loop, `(…|X{1,k}|…)*` is
`(…|X|…)*`, and `+` the same, since a run of `X{1,k}` laps is a run of `X`
laps and an `X` lap is an `X{1,k}` one. `X` costs less than `X{0,k}` and
no more than `X{1,k}`, so 4.3 holds, and every part of a sequence (5.1)
then saves a state. The table's `(?:a{1,2}|b)*`, `(?:a{1,2})*` and
`(?:e+|y)*` are `(?:a|b)*`, `a*` and `(?:e|y)*`; `(?:a{1,2}|a{0,2}|\b)+`
is `a*`.

### 4.2 Exact

Theorem 2 with `m = ∞` (3.3): `S* = P*`, `S+ = P+ | Z`, and
`S{n,} = P{0,∞} = P*` for every `n` when `Z` holds everywhere. The rule
computes `Z_S` and `P_S` (3.1) only where they are immediate: a zero-width
branch is all `Z` (its spans are all empty), a consuming branch is all `P`
(first row of the table of 3.1), and `X{0,k}` with a consuming `X` splits
into `ε` and `X{1,k}` (repetition row); an alternation is the union of its
branches.

The result has no zero-width lap: `P` has no zero-width path (its branches
consume, or are `X{1,k}` with a consuming `X`) and `Z` is outside the loop,
so the loop adds no zero-width cycle (3.7). `hir_optimize` is bottom-up: a
loop inside the body is rewritten before the outer loop is examined.

Checked against the regex crate: 20 pairs equal on every haystack and
context, 5 deliberately wrong variants caught (record).

### 4.3 No budget, guard or switch

- **Size.** Every branch of `S` is kept once (`X{0,k}` becomes `X{1,k}`);
  nothing is copied.
- **Counts.** The upper bound stays unbounded, the lower bound drops to 0
  or stays 1, `X{1,k}` keeps `k`: `check_repetition` accepts every count it
  accepted.
- **Estimate.** `estimate_nfa_states` never grows. Branch by branch, the
  part in `P` costs no more than the branch (`X{1,k}` one split less than
  `X{0,k}` when `k` is bounded, `X+` the same as `X*` or one less), and the
  zero-width branches and their splits leave the loop. `S*` costs
  `|S| + 1` and `P*` `|P| + 1`; `S+` costs `|S| + 1` and `P+ | Z` at most
  `|P| + 1 + |Z| + 1 = |S| + 1`; `S{n,}`, `n ≥ 2`, costs `n·|S| + 1`
  against `|P| + 1` for `P*`. `try_unroll`'s cost is the estimate, so every enclosing repetition
  unrolls at least what it unrolled, and `max_estimated_states` rejects
  nothing new.
- **Loops.** The builder never unrolls an unbounded repetition: it makes a
  loop, `n - 1` copies and a loop, or a counter. The only bounded
  repetition the rule creates is `X{1,k}` inside `P`, which costs less than
  the `X{0,k}` it replaces.

So step 1 is a pattern-to-pattern rewrite like the others in
`hir_optimize`: estimation, building and every engine see the rewritten
tree (`parse_hir`, `lib.rs:1177`; `build_with_syntax`, `lib.rs:3003`),
with no estimate change and nothing to switch off. `RegexBuilder::build`
(`lib.rs:3007`) still builds an HIR as given, cycles included. Measured on
the grammar: no engine lost, no new compile error, NFA state bytes over
the changed patterns -22% (default) and -19% (counters kept).

One way to lose an engine remains, through `merge_repetitions`, which
merges adjacent bounded repetitions with equal bodies before trying to
unroll them. A rewrite inside the bodies can make them equal:
`(?:(?:\b|a)*b){0,5}(?:a*b){0,5}x` becomes
`(?:a*b){0,5}(?:a*b){0,5}x`, merged into `(?:a*b){0,10}`, over the unroll
limit: Tier 1 is lost (grouped, compiled control, Tier 3, Tier 4
gained). That is what the builder does with the pattern written that way,
and what stripping captures already does: `(?:(a*)b){0,5}(?:a*b){0,5}x`
loses Tier 1 the same way today. The merge is the cause (section 12); the
grammar fuzz never produced such a pair.

### 4.4 Where

`hir_optimize.rs`, `HirOptimizer::rewrite_node`, `HirKind::Repetition`
branch: `without_zero_width_laps(rep.min, rep.max, rep.greedy, sub)` in
place of `collapse_repetition(...)`, falling back to `collapse_repetition`
when the rule does not apply. `zero_width_laps` decides that by reference
(`Some(Z holds everywhere)` when it applies); `HirOptimizer::analyze`
calls it too, so that a loop the rule rewrites is never found optimal and
moved as written (`test_analysis_agrees_with_full_rewrite`, with loops in
`RULE_PATTERNS` and the zero-width grammar). The module documentation lists
it as transformation 6. It reuses `is_zero_width`,
`matches_empty_everywhere` and `collapse_repetition`, and adds:

`has_zero_width_path`: `Empty`, `Look`: true. `Literal`: only if empty.
`Class`: false (an empty class never matches and has no zero-width path).
`Capture`: its sub. `Concat`: all parts. `Alternation`: any. `Repetition`:
`min == 0` or its sub. This is exactly "`z` is not none" (3.1).
`properties().minimum_len() == Some(0)` alone is not enough: regex-syntax
gives `None` for a repetition of a never-matching class even with
`min == 0`, which has a zero-width path in the NFA. But `None` only comes
from a never-matching class below, through every kind of node, and where
the length is `Some` it is 0 exactly when such a path exists. So the
implementation reads the cached length and walks only where it is `None`:
O(1) per call, except below a never-matching class, where the walk costs
`O(depth × size)` under regex-syntax's nest limit (250). A test checks it
against the plain walk on every node of a grammar with never-matching
classes.

`P+ | Z` is an alternation that only the rule exposes: in a loop of loops
(`(?:Z_2|b|(?:Z_1|a)+)+`), each level takes the branches of the `Z`s
below it into its chain again, `O(size × depth)`, the cost the alternation
chains of `HirOptimizer` leave for any alternation a rule exposes. 80
levels of 1,000-member zero-width runs (a 1.4 MB pattern) take 135 ms,
against 66 ms to optimize the result again, where the rule does not fire.

The prototype (`small-rule.patch` in the record) is 70 lines. Its
`SMALL_RULE` toggle exists for the harnesses only: do not copy it.

### 4.5 What step 1 leaves

| Shape | Example | Why step 1 leaves it |
|---|---|---|
| bounded loop | `(?:\b\|a){1,40}`, `(?:a?){3,5}` | unrolled, it makes no loop; whether it is unrolled is only known in the builder (7.2); rewriting it in `hir_optimize` can lose Tier 1 (3.9) |
| lower bound of 2 or more, `Z` with assertions | `(?:\b\|a){2,}` | needs `T_n` (3.3): copies of `P` |
| any other branch that can match empty | `(?:a?\b)+`, `(?:a?\ba?)*`, `(?:(?:\b\|a){0,3}\|b)*` | `p` of a concatenation copies its tail (3.1, 6.6); a bounded inner loop is left, so its outer one is. A guarded lap is taken where `Z` is not used (below), a sequence of parts that all match empty everywhere (`(?:a?b?)*`) since 5.1 |

Guarded laps, implemented 2026-12-17: a branch `G1…X{0,k}…Gj` of the body,
a concatenation whose parts are all zero-width but one `X{0,k}` of a
consuming `X`. No part in front of `X{0,k}` has a `p`, so the branch's `p`
(3.1) is the one term `G1…X{1,k}…Gj`, with no tail copied, and its `z` is
`G1…Gj`. Where the loop does not use `Z` (`S*`, or a `Z` that holds
everywhere through another branch: the `P*` rows of 4.1), the branch goes
to `P` as its `p`, once, and `X{1,k}` costs no more than `X{0,k}`, so 4.3
holds. Where `Z` is used (`S+`; `S{n,}`, `n ≥ 2`, is left anyway), `z`
would copy the zero-width parts into `Z`: one state or more per loop,
multiplied by an enclosing count (`(?:(?:a?\b)+){500}` would go from 2,000
to 2,500 estimated states, over the limit), so the loop is left as
written. `(?:a?\b)*` is `(?:a\b)*`, `(?:a?\b|b?)+` is `(?:a\b|b)*`, and
`(?:a?\b)+` is left. A second part that is not zero-width (`(?:a?\ba?)*`)
makes `p` two terms, the second a copy of the tail, and the branch is
left. None of the three corpora has a loop this takes; its effect on the
grammar fuzz was not measured.

`?` and `{1}` make no loop and have no cycle. Loops the builder makes
itself (`decompose_unbounded`'s `X{n-1}X+`) come from `X{n,}`, `n ≥ 2`,
which step 1 has already rewritten or left.

On the grammar, step 1 removes 1,061 of 2,558 zero-width cycle rejections
in the default configuration (41%), 801 of 3,217 with counters kept (25%)
and 836 of 3,363 with counters kept and decomposed (25%). The first
prototype, which also rewrote `{0,m}` and `{1,m}`, removed 41%, 43% and
41%: the difference is bounded loops that get a counter when nothing is
unrolled.

### 4.6 Tests

**Existing tests that change.** With the prototype,
`cargo test --release -p rethoc-engine --lib` passes 1,141 tests and fails
9, listed here; no match result changed. A pattern whose cycle step 1
removes no longer covers the cycle handling it was written for, so each
keeps its new form and gets a companion that step 1 leaves: same
haystacks matched (regex crate, every haystack up to 8 bytes over the
test's alphabet) and the same engines as the original today (record).

| Test | Why it fails | Change |
|---|---|---|
| `hir_optimize::tests::test_keep_conditional_empty_matches` (`hir_optimize.rs:512`) | expects `(?:\b\|a)*x` unchanged; now `a*x` | move it to the rewrite tests; `(?:\b\|a)?x`, `(?:\b\|a){2,}x`, `(?:\ba?)*x` stay unchanged |
| `dfa::tier1::assertion_tests::generated_loop_retains_a_compiled_epsilon_cycle` (`assertion_tests.rs:162`) | the generator's `(?:{first}{second}\|a)*` becomes `a*`: no cycle | in the generator (`assertion_tests.rs:121`) and this test, `(?:{first}{second}a?\|a)*.{second}{first}`: still a cycle and Tier 1 (checked for `\b(?m:^)`, `$\b{start}`, `\B\B`); update the generator's comment |
| `tests::test_decompose_unbounded_is_the_written_decomposition` (`lib.rs:16934`) | `(?:e\|){2,}d` becomes `e*d` (estimate 3), the written `(?:e\|)(?:e\|)+d` becomes `(?:e\|)e*d` (5) | move `(?:e\|){2,}d` to `DECOMPOSE_MATCH_ONLY` (`lib.rs:16907`) |
| `test_epsilon_cycle_assert_oom` (`lib.rs:12532`), `^a{2,5}(?:b\|\b\|\B)*$` | memory 1,252 to 1,116 | new size; companion `^a{2,5}(?:(?:b\|\b\|\B)b*)*$` |
| `test_tier3_break_path_epsilon_cycle` (`lib.rs:14116`, Bug 59), `^y{4,30}((x\| *\| +))*$` | 2,136 to 2,102 | new size; companion `^y{4,30}((x\| *\| +) *)*$` |
| `test_min_zero_inside_one_plus` (`lib.rs:6914`), `^x(a{0,2})+y$` | 1,082 to 1,048 | new size; companion `^x(a{0,2}a?)+y$` |
| `test_nfa_unbounded_nullable_counter_body` (`lib.rs:14222`, Bug 61), `(e*){2,}d` | 1,000 to 904 | new size; companion `(e*e?){2,}d` |
| `test_nfa_unbounded_nullable_counter_body_kept_counter` (`lib.rs:14235`), `(e*\|y){40,}d` | declared tier 0, now 1 | new tier and size; companion `(e*e?\|y){40,}d` |
| `test_nfa_unbounded_nested_nullable_counter_bodies` (`lib.rs:14248`), `^((e*){30,}f?){30,}d$` | 1,270 to 1,203 | new size; companion `^((e*e?){12,}f?){30,}d$` (with `{30,}` inside, the longer body exceeds `max_estimated_states`) |

Since guarded laps (4.5), `(?:\ba?)*x` is rewritten: the unchanged
pattern of `test_keep_conditional_empty_matches` is `(?:\ba?)?x`, and the
Tier 1 generator's body is `{first}{second}(?:a?){1,2}`, a bounded loop
that no rule takes.

Since the sequence identity (5.1), the companions whose laps were
sequences (`a{0,2}a?`, `e*e?`, ` *` after a part) keep their cycle through
a bounded loop instead, which no rule takes: `^x((?:a{0,2}){1,2})+y$`,
`((?:e*){1,2}){2,}d`, `((?:e*){1,2}|y){40,}d`,
`^(((?:e*){1,2}){12,}f?){30,}d$`, `^y{4,30}((x| *| +)(?: *){1,2})*$`; and
`^((e*){30,}f?){30,}d$` is rewritten whole, moving from Tier 0 to Tier 1.

**New tests.**

- `hir_optimize` unit tests: the pairs of the record as `assert_opt`
  cases (written, expected), and the shapes of 4.5 unchanged.
- `rewritten_zero_width_patterns` (`hir_optimize.rs:642`) feeds
  `test_zero_width_rewrites_match_the_oracle` (the regex crate on the
  pattern and its optimized form) and `test_zero_width_rewrites_on_every_engine`
  (`lib.rs:17195`, every engine). Add wraps that reach the rule:
  `(?:{}|a)*`, `(?:{}|a)+`, `(?:{}|a?)+`, `(?:{}|a{0,2})+`, `(?:{}|a){2,}`,
  `(?:{}|a{0,2}|b)*`, each next to a basic item or an atom (the full
  pairwise product of the other wraps would triple the tests' time).
  regex-syntax prints a repetition of a repetition without a group
  (`(?:a{1,2})*` as `a{1,2}*`); the regex crate reads that stacked form as
  meant. Only `?` after a repetition would be misread (`(?:X+)?` printed
  as the lazy `X+?`), and step 1 makes no such form: `?` over its loop
  collapses to `*`.
- No engine lost: the rule has no switch, so there is no permanent A/B
  test. Run the record's A/B harness on the implementation with a local,
  uncommitted toggle, both seeds, and compare with the record.

**Wider checks.** Corpus reports (`et_report`, `snort_report`,
`crs_report`): unchanged. `rethoc check fuzz` and `sweep` batches, scoped
to what the change reaches. Compile path only: no Callgrind gate.

### 4.7 Acceptance criteria

1. Every engine agrees with the regex crate on the new wraps, whole and
   split, Tier 3 aside; the identity tests pass.
2. The shapes of 4.1 leave no zero-width cycle; the shapes of 4.5 are
   rejected as today.
3. No engine lost and no new compile error in the A/B, both seeds, three
   configurations; no NFA change on ET Open, Snort, CRS.
4. The tests of 4.6 changed as described, cycle handling covered by the
   companions.
5. The Tier 4 bug of section 12 fixed first or in the same change (done:
   Bug 83).

### 4.8 Evidence

Details and raw outputs in the record.

- **Identities:** 20 pairs equal on every haystack up to 6 bytes over
  `a b _ space \n` (19,531) in 42 contexts; 5 wrong variants differ
  (dropping `Z` from `{1,5}`, a `{2,}` or `{2,4}` without `T_n`, dropping
  the `ε` of an `X{0,k}`).
- **Prototype A/B:** 20,000 grammar patterns (two seeds), default, counters
  kept, counters kept and decomposed. Tier 0 of every changed build agrees
  with the regex crate on every haystack up to 5 bytes, whole and split in
  two (about 92 million runs of the other engines). Rejections as in 4.5.
  No new compile error, no engine lost. Gained, default: grouped 2,124,
  compiled control 1,062, Tier 1 41; counters kept: grouped 1,736,
  compiled control 868, Tier 1 100, Tier 4 50.
- **Corpora:** no NFA change on ET Open, Snort, CRS, either configuration.
- **Constructed cases:** the merge of 4.3; the Tier 1 losses of the first
  prototype (3.9); the Tier 4 route of section 12.

## 5. Decision: what step 1 leaves

Both options start from step 1.

### 5.1 Option A: reject them at engine level (recommended)

The shapes of 4.5 stay rejected as today: `Rejection::ZeroWidthCycle` in
the shared analysis (grouped NFA, sparse counting, compiled control), the
zero-width counter body in Tier 2. Tier 1 and the NFA run them, Tier 3 and
Tier 4 as today.

- No engine change.
- Documentation: the `Rejection::ZeroWidthCycle` comment, the Tier 2
  zero-width counter body comment, and the grouped and compiled-control
  plans name the shapes of 4.5 as what still makes a zero-width cycle.
- The cycle handling stays reachable through those shapes and covered by
  the companions of 4.6.

Optional, exact and cheap: an unbounded loop over a sequence whose parts
all match empty everywhere, `(R1…Rk)* = (R1|…|Rk)*`, and `+` the same
(the body matches empty everywhere); step 1 then applies to the
alternation: `(?:a?b?)*` to `(?:a?|b?)*` to `(?:a|b)*`. Proof: each `Ri`
is contained in the sequence, whose other parts contain `Id`, and the
sequence in `(R1|…|Rk)^k`. Not valid with bounds (`(?:a?b?){0,2}` matches
`aab`, `(?:a|b){0,2}` does not) or with a part that only matches empty
where an assertion holds (`(?:a?\b)*` is not `(?:a|\b)*`). The record
checks 6 such pairs equal and 4 wrong variants. The alternation can cost
up to `k - 1` more split states (`(?:(?:ab)*(?:cd)*)*`), so apply it only
when the result's estimate is not larger. Its effect on the grammar fuzz
was not measured.

Implemented (2026-12-17) without the estimate condition, which always
holds once `X{0,k}` goes to `P` as `X` (4.1): the identity applies exactly
when step 1 then takes the loop. In the rule it is one more kind of branch
of the body (`Lap::Sequence`): a concatenation whose parts all match the
empty string everywhere stands for its parts, an alternation part for its
branches, each of them one of the kinds of 4.1, a guarded lap (4.5) or a
sequence again. Replacing one branch `R1…Rk` of an unbounded loop's body
by `R1|…|Rk` is the identity above with the other branches alongside: each
`Ri` is part of `R1…Rk`, and `R1…Rk` of `(R1|…|Rk)^k`. The body then
matches the empty string everywhere, so `Z` is not used and `S{n,}` is
`P*` for every `n`. `P` is deduplicated, since parts can repeat
(`(?:a?a?)*` is `a*`). The alternation adds `k - 1` splits, and each part
saves at least one state: a part that matches the empty string everywhere
is, or has a branch that is, `X{0,k}` (one state saved by `X`), a
zero-width branch (dropped, `Z` not being used) or a sequence again, which
saves one more than it adds. So the estimate does not grow:
`(?:(?:ab)*(?:cd)*)*` is `(?:ab|cd)*`, 7 estimated states down to 6.

### 5.2 Option B: the full rule

Sections 6 to 11: every loop, rewritten in the NFA builder where it makes
the loop (unbounded loops before `decompose_unbounded`, counters after
`try_unroll` fails), with a node budget, a rewrite-aware estimate, a guard
and a builder switch. Without step 1 it removes 96% of the fuzz rejections
in the default configuration and 99% with counters kept, against step 1's
41% and 25%.

Costs: about 250 lines plus the hooks, estimate and guard; NFA state bytes
+25% and +28% over the rewritten patterns; a second build for patterns
whose rewritten loops end with a counter; tests built with the rewrite off
to keep cycle handling covered (9.1).

On top of step 1: the builder sees step 1's output, so the measurements of
section 11 (taken without step 1) bound what B adds and must be taken
again; some tests of 9.1 are already changed by step 1 (4.6);
`has_zero_width_path` is shared. B can be staged: its counter hook (7.2)
restricted to step 1's shapes on `{0,m}` and `{1,m}` copies nothing, so it
needs no budget; whether it needs the guard or the estimate change is not
known, as that stage is not prototyped.

### 5.3 Choosing

- **A** if no rule set needs the shapes of 4.5. None of the three corpora
  has a loop over a body that can match empty, so A loses nothing
  measurable there. What it gives up: compiled control stays short of a
  superset of Tier 1 on these shapes.
- **B** if compiled control or the grouped NFA must accept every pattern
  Tier 1 accepts, construction limits aside, or a rule set brings such
  loops.

Recommendation: A, and revisit when a corpus or a user brings such
patterns.

## 6. Option B: algorithm

Sections 6 to 11 are the full rule, to implement only if option B is
chosen (5.2). They were written and measured without step 1.

When the NFA builder makes a loop (`X*`, `X+`, `X{n,}`, or a bounded
`X{n,m}` that it does not unroll and gives a counter) and the body `X` can
match without consuming a byte, it builds an equivalent expression instead,
in which every lap of every loop consumes at least one byte.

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

### 6.1 `has_zero_width_path`

The function of step 1 (4.4), shared. `Empty`, `Look`: true. `Literal`: only if empty. `Class`: false (an empty
class never matches and has no zero-width path). `Capture`: its sub.
`Concat`: all parts. `Alternation`: any. `Repetition`: `min == 0` or its
sub. This is exactly "`z` is not none". Do not use
`properties().minimum_len() == Some(0)`: regex-syntax gives `None` for a
repetition of a never-matching class even with `min == 0`, which has a
zero-width path in the NFA.

### 6.2 `z` and `p`

The table of 3.1, with the first row checked first in `p`: a part without a
zero-width path is its own `p`. Without that shortcut a consuming
concatenation is split for nothing (`(?:\b{end}|b) ` into
`b |\b{end} `), and the copies cost unroll budget.

### 6.3 `rewrite`

Bottom-up over the body: a repetition whose rewritten body has a zero-width
path becomes `repeat(body, n, m)`; other nodes are rebuilt from their
rewritten children; a sub-tree holding no such repetition is copied as is.
Captures are dropped (`hir_optimize` has already stripped them, and the
engine ignores them).

### 6.4 `repeat(body, n, m)`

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

### 6.5 Termination

The builder hands the result back to `hir2postfix` (section 7), which meets
its repetitions again; their bodies have no zero-width path, so
`loop_without_zero_width_laps` returns `None` at its first check.

### 6.6 Size and budget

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

Measured on 3,000 grammar patterns, with the guard of 7.4 (record):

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

## 7. Option B: where it runs

Line numbers are those of `21d835a`.

### 7.1 Unbounded loops

`hir2postfix`, `HirKind::Repetition` branch (`lib.rs:2616`), after
`check_repetition` and before `decompose_unbounded`: if `max` is unbounded
and `loop_without_zero_width_laps` returns `Some(rw)`, mark the build as
rewritten and return `self.hir2postfix(&rw)`. `?` and every bounded
repetition go on as today.

### 7.2 Counters

`emit_repetition` (`lib.rs:2671`) and `emit_bounded_repetition`
(`lib.rs:2379`, used for runs merged by `merge_repetitions`), after both
`try_unroll` attempts failed and before the two counter branches: if
`Some(rw)` for `(sub, min, Some(max))`, mark the build and
`self.hir2postfix(&rw)`. `min` and `max` are the counts the function
received (merged ones included). An unrolled repetition makes no loop and is
left alone; the loops inside its copies are handled when each copy is
emitted. Both functions must be hooked and both must mark the build: the
prototype first marked only one, and the guard of 7.4 missed 3 of 9 cases.

### 7.3 Estimate

`estimate_nfa_states` (`lib.rs:2153`, repetition branch at `2183`) estimates
an unbounded loop with a zero-width path by its rewrite, when the rewrite is
on and within budget. A bounded repetition keeps its "as if unrolled"
estimate, which is what the builder does when it unrolls. This keeps
`run_match_test`'s check that the estimate equals the state count of a
Tier 1 pattern (`lib.rs:6020`): without it `^a{2,5}(?:b|\b|\B)*$` estimates
13 for 9 states; with it they agree. `try_unroll` then sees the size of the
body it will actually emit.

### 7.4 Guard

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

### 7.5 Switch

A crate-private field on `RegexBuilder` (rewrite on by default), read by
7.1 to 7.3, set off by the guard's second build and by tests (9.1). No
`RegexConfig` field: the rewrite changes no result, only which engines are
eligible. The prototype uses a global `AtomicBool` for its harnesses
instead: do not copy that.

### 7.6 Limits

Counts as in 3.5; node budget as in 6.6; `MAX_COUNTERS` and
`PatternTooComplex` through the guard. The grouped and compiled-control
construction limits are unchanged and apply to the rewritten NFA.

## 8. Option B: prototype

`plans/verification/zero-width-repeats/prototype.patch`, against `21d835a`:
`zero_width.rs`, the hooks of 7.1 and 7.2, the estimate of 7.3, the guard of
7.4, and `matches_empty_everywhere` made `pub(crate)`. Prototype-only parts
not to copy: the public `ZERO_WIDTH_REWRITE` toggle (7.5), the `ZW_MUL` and
`ZW_ADD` environment variables (budget sweep), the recursive
`has_zero_width_path` calls (6.6), the `PROTOTYPE` comments.

## 9. Option B: tests

### 9.1 Existing tests that change

With the prototype, without step 1, `cargo test --release -p
rethoc-engine --lib` passes 1,134 tests and fails 16, all listed here. No match result changed in any of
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
of one. That handling stays reachable (6.6, 7.4), so keep those tests on a
build with the rewrite off instead of deleting them, and add the rewritten
case next to them. Give `run_match_test` a fourth pass (`lib.rs:5985`;
today: as declared, unrolling off, unrolling and merging off) that builds
with the rewrite off, so the match tables keep exercising cycle handling.

### 9.2 New unit tests (`zero_width.rs`)

- The identities of the record (section 11) as pairs: the rewrite of the
  written repetition equals the parse of the expected form, and both agree
  with the regex crate on `hir_optimize::tests::small_haystacks` inside
  contexts (`^`, `\b`, `a`, ` ` before; `$`, `\b`, `a` after).
- The invariant of 3.5 on results; no count above the original; the `p`
  shortcut (`(?:\b{end}|b) ` is not split).
- Budget: `(?:\b|a){40}` (union form, 40 alternatives) returns `None`, and
  with counters kept is still rejected as a zero-width cycle.
- Termination: rewriting a result again returns `None`.

### 9.3 Matching

`hir_optimize::tests::rewritten_zero_width_patterns` and
`test_zero_width_rewrites_on_every_engine` (`lib.rs:17195`) already run
every engine on a grammar of zero-width patterns; add nested loops over
bodies that can match empty, and contexts. Or port the record's grammar as a
fixed-seed test: a few hundred patterns, every engine against the regex
crate, whole and split in two. Skip Tier 3 as existing tests do
(`Tier3Known`) and the Tier 4 case of section 12 until it is fixed.

### 9.4 No engine lost

A test that builds a fixed set of grammar patterns with the rewrite on and
off, in the default configuration and with counters kept, and asserts that
no engine eligible with the rewrite off is lost with it on, and that no
build fails that did not fail before.

### 9.5 Wider checks

- Corpus reports (`et_report`, `snort_report`, `crs_report`): unchanged.
- `rethoc check fuzz` and `sweep` batches with `--compiled-control` and
  `--unroll-limit 0`, scoped to what the change reaches.
- Performance: compile path only, matching hot paths untouched; no
  Callgrind gate unless the implementation touches `dfa/` or the grouped
  matchers. Patterns without such loops pay one `has_zero_width_path` walk
  per loop.

## 10. Option B: acceptance criteria

1. Every engine agrees with the regex crate on the grammar batch (9.3),
   whole and split, Tier 3 aside.
2. With the rewrite on, a zero-width cycle rejection only remains for a loop
   over budget or a build the guard replaced.
3. No engine lost and no new compile error (9.4), on the grammar batch and
   on the corpora.
4. Corpora unchanged: no NFA, admission, eligibility or auto-selection
   change on ET Open, Snort, CRS.
5. The tests of 9.1 updated as described, with cycle handling still covered
   by builds with the rewrite off.
6. The Tier 4 bug of section 12 fixed first or in the same change: the
   rewrite makes Tier 4 the automatic choice for more patterns (done:
   Bug 83).

## 11. Option B: evidence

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
- **Existing tests:** section 9.1.

## 12. Pre-existing engine bugs found

The fuzz of both prototypes checks every eligible engine, so it found
engine bugs that come from neither rule: on the same changed build, tier 0
(the NFA simulation) gives the right answer and the engine does not. They
are to be fixed separately; the Tier 4 one before or with step 1 (4.7) and
option B (10), and it is (Bug 83). The cases constructed for step 1 also
found a builder issue that loses an engine without a wrong answer (last
paragraph).

**Tier 4: `$` followed by a start assertion, on the empty haystack.** With
`max_unroll_states: 0`, Tier 4 answers false for `b{0,2}$^` on `""` (the
regex crate: true). Same for `b{0,2}\z\A` and `b{0,2}$(?m:^)`; `b{0,2}^`,
`b{0,2}$` and `b{0,2}$$` are right. In the default configuration, Tier 4 is
wrong for `b{0,50}$^` on `""` too. Without any rewrite, the automatic
selection picks Tier 4 for `(?:b{1,3}){0,3}$^` with counters kept and the
default matcher answers false on `""`. With the full rule, 2 grammar patterns
(with counters kept, with and without `decompose_unbounded`) move from the
NFA to Tier 4 and inherit the bug:
`(?:(?:(?:b|^)){0,3}){3,3}(?:$(?m:^)){1,3}(?:^|b)` and
`(?:(?:(?: ^|(?:a){1,3})|(?:[a ]|$^))){2,3}` on `""`. Step 1 reaches it
too, through patterns its grammar fuzz did not generate: with counters
kept, the automatic selection moves `(?:\b|(?:b{1,3}){1,3})*$^`,
`(?:\b|(?:b{1,3}){0,3})*$^` and `(?:\b|b{1,3})*$^(?:(?:c{1,3}){2,5})?`
from the NFA (right) to Tier 4 (false on `""`).

Found later: the default configuration reaches it too, without any
rewrite. The automatic selection picks Tier 4 for `(?:(?:ab){1,40}c){0,5}$^`
(the inner count does not unroll), false on `""`.

Fixed by Bug 83 (`docs/bugs/083-tier4-start-assertion-after-end.md`): the
`$` trace of Tier 4 dropped every start assertion after `$`. With the fix
applied on top of each prototype (`small-rule.patch`, `prototype.patch`),
with counters kept, with and without `decompose_unbounded`, the automatic
selection picks Tier 4 for `(?:b{1,3}){0,3}$^` and the three step-1
patterns on both prototypes, and for the two grammar patterns on the full
rule (step 1 leaves them on the NFA). All agree with the NFA and the regex
crate on every input over `ab \n` up to length 4 (`tier4-fix-routes.txt`).

**Tier 3, never selected automatically, known broken.** With counters kept,
`b{0,2}$^` and `b{1,3}$^` match `b` (false positive). Counting each pattern
once per configuration, the full rule's fuzz found 126 cases where Tier 3
becomes eligible with the rewrite and is wrong, 17 where it is wrong with or
without the rewrite, and 2 where it was right before the NFA changed, with
tier 0 right after. Step 1's fuzz found 6, 14 and 2 (the last one the same
pattern as for the full rule: both rewrite its `(?:(?:$| ))*` to ` *`).
Both false positives and false negatives, mostly around start assertions
after consumption (`b(?m:^)`) or `$` followed by `^`. Examples are in the
record.

**Merging can lose Tier 1** (an eligibility loss, not a wrong answer).
`merge_repetitions` merges adjacent bounded repetitions with equal bodies
before trying to unroll them. So `a{0,30}a{0,5}x` gets a counter (Tier 2;
Tier 1 with merging off) although each piece unrolls, and
`(?:(a*)b){0,5}(?:a*b){0,5}x`, whose bodies are equal once `hir_optimize`
strips the capture, loses Tier 1 the same way. The option's documentation
says that merging "often enables a faster execution tier"; here it
disables one. A fix would merge only when the merged run still unrolls or
the pieces would get counters anyway. Step 1 can produce such pairs
(4.3).

## 13. Risks

Step 1:

- More patterns reach Tier 4 (the bug of section 12 is fixed, Bug 83).
- A rewrite can make two adjacent bounded bodies equal, and their merge
  can lose Tier 1 (4.3, section 12).
- Engines become eligible for more patterns, Tier 3 included; it is never
  selected automatically.
- Zero-width cycles remain for the shapes of 4.5 (by design under
  option A).

Option B:

- Rare zero-width cycles remain by design (budget, guard).
- Larger NFAs for rewritten patterns (+25% to +28% state bytes in the
  fuzz); construction limits still apply.
- The estimate and the builder must use the same function and switch, or
  the Tier 1 estimate check and `try_unroll` drift.
- Tier 3 becomes eligible for more patterns it gets wrong; it is never
  selected automatically.
- A second build for patterns whose rewritten loops end with a counter.

## 14. Implementation steps

Step 1:

1. Fix the Tier 4 bug of section 12 (separate change, before or with step
   1), with the repros there as tests. Done: Bug 83.
2. `without_zero_width_laps` and `has_zero_width_path` in `hir_optimize`
   (4.1, 4.4), the module documentation (transformation 6; the
   `(?:\b|a)*x` example of transformation 4 stays true), unit tests and
   oracle wraps (4.6).
3. The tests of 4.6, with their companions.
4. The A/B with a local toggle, corpus reports, CLI batches (4.6).
5. Decide (section 5).

Option A:

6. The documentation of 5.1. Optionally the sequence identity of 5.1, with
   its estimate check, unit tests and an A/B.

Option B:

6. `zero_width.rs` and its unit tests (9.2); the builder switch (7.5), the
   hooks (7.1, 7.2), the estimate (7.3) and the guard (7.4); measure again
   on top of step 1.
7. The tests of 9.1 that step 1 has not already changed; add 9.3 and 9.4.
8. Corpus reports and CLI batches (9.5).
9. Documentation: `Rejection::ZeroWidthCycle` and the Tier 2 zero-width
   counter body comment (now only reached by fallbacks), and the grouped
   and compiled-control plans' notes on zero-width cycles.
