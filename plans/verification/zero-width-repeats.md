# Loops without zero-width laps: verification record

Design: [loops without zero-width laps](../zero-width-repeats.md).
Engine baseline: `21d835a`. No engine change is merged with this record:
the prototype is a patch kept here, and the harnesses are standalone
programs that run as `rethoc-engine` examples once copied there.

What was checked, from the most abstract to the engine itself:

1. the identities of the plan's sections 3.2 to 3.4, against the regex crate
   (no rethoc code involved);
2. a reference rewrite of whole patterns on the HIR, against the regex
   crate, and its effect on rethoc's admission (no engine change);
3. the prototype in rethoc's NFA builder, A/B against the same builder with
   the rewrite off, on generated patterns and on three corpora, every
   eligible engine checked against the regex crate;
4. the existing test suite with the prototype.

This is bounded testing (every haystack up to 5 or 6 bytes over a small
alphabet, a pattern grammar of depth 4) plus the proof of the plan, not a
formal verification.

## Files

In `zero-width-repeats/`:

| File | What |
|---|---|
| `prototype.patch` | the prototype (plan section 6), against `21d835a` |
| `zw_identities.rs`, `zw_counter_identities.rs` | identity checks (step 1) |
| `zw_rewrite.rs` | reference HIR rewrite, `fuzz` and `corpus` modes (step 2) |
| `zw_builder.rs` | A/B of the prototype, fuzz and `corpus` modes (step 3) |
| `zw_debug.rs` | one pattern and haystack, every engine and configuration, rewrite on and off |
| `identities.txt`, `counter-identities.txt` | step 1 outputs |
| `reference-fuzz.txt` | step 2 output, both forms |
| `builder-fuzz-seed1.txt`, `builder-fuzz-seed2.txt` | step 3, 10,000 generated patterns per seed, final prototype |
| `builder-fuzz-unguarded-seed1.txt`, `builder-fuzz-unguarded-seed2.txt` | the same before the guard (plan 5.4) was added |
| `budget-*.txt` | step 3 on 3,000 patterns per budget (plan 4.6) |
| `corpus-builder.txt` | step 3 on ET Open, Snort, CRS |
| `lib-tests.txt` | step 4: failing tests with the prototype |
| `engine-bug-repros.txt` | `zw_debug` on the repros of plan section 10 |

## Reproduce

From the repository root, on `21d835a` (or a descendant where the patch
applies). Use an isolated target directory; a shared one can link a stale
engine into the examples.

```sh
v=plans/verification/zero-width-repeats
export CARGO_TARGET_DIR=$PWD/target/zw CARGO_BUILD_BUILD_DIR=$PWD/target/zw

# Step 1 and step 2 run on the unpatched engine.
cp $v/zw_identities.rs $v/zw_counter_identities.rs $v/zw_rewrite.rs rethoc-engine/examples/
cargo build --release -p rethoc-engine --example zw_identities \
  --example zw_counter_identities --example zw_rewrite
target/zw/release/examples/zw_identities
target/zw/release/examples/zw_counter_identities
target/zw/release/examples/zw_rewrite fuzz 3000

# Step 3 and step 4 need the prototype.
git apply $v/prototype.patch
cp $v/zw_builder.rs $v/zw_debug.rs rethoc-engine/examples/
cargo build --release -p rethoc-engine --example zw_builder --example zw_debug
export ZW_MUL=8 ZW_ADD=64           # the budget of plan 4.6
target/zw/release/examples/zw_builder 10000            # seed 1
target/zw/release/examples/zw_builder 10000 12345      # seed 2
for c in et-open snort-community owasp-crs; do
  python3 -I -c '
import json, sys
seen = {}
for line in open(sys.argv[1]):
    p = json.loads(line).get("pattern")
    if p is not None:
        seen.setdefault(p)
open(sys.argv[2], "w").write("\0".join(seen))' corpus/$c/patterns.jsonl target/zw/$c.bin
done
target/zw/release/examples/zw_builder corpus target/zw/et-open.bin \
  target/zw/snort-community.bin target/zw/owasp-crs.bin
cargo test --release -p rethoc-engine --lib
```

The budget sweep sets `ZW_MUL` and `ZW_ADD` to `4 32`, `8 64`, `16 128` and
`100000 100000` and runs `zw_builder 3000`. `zw_rewrite corpus <files>`
takes the same corpus files. The `.bin` files are the unique non-null
patterns of each corpus, in order, NUL-separated: 5,410, 633 and 303
patterns. Remove the copied examples and `git checkout` the engine
afterwards.

## Step 1: identities

`zw_identities` and `zw_counter_identities` compare pairs of patterns with
the regex crate (`(?s-u)`, bytes) on every haystack up to 6 bytes over
`a b _ space \n` (19,531 haystacks), each pattern wrapped in 42 contexts:
`{"", ^, \b, \B, a, space, b}` before and `{"", $, \b, \B, a, space}` after.

Equal on every haystack and context, as the plan predicts (27 pairs):

- star: `(?:\b|a)*` = `a*`; `(?:\B|a|b)*` = `(?:a|b)*`; `(?:a?\b)*` =
  `(?:a\b)*`; `(?:(?:a|)\b)*` = `(?:a\b)*`; `(?:\b|a|b\B)*` = `(?:a|b\B)*`;
  `(?:a?\b?b?)*` = `(?:a\b?b?|(?:\b|)b)*`; `(?:^|a)*b` = `a*b`;
- plus: `(?:a|\B)+` = `(?:\B|a+)` = `(?:a|\B)a*`; `(?:a?\b)+` =
  `(?:\b|(?:a\b)+)`; `(?:a?\b?b?)+` = `(?:\b|)|(?:a\b?b?|(?:\b|)b)+`;
  `(?:\b|a){2,}` = `(?:\b|a){2}a*`;
- counted: `(?:\b|a){0,3}` = `a{0,3}`; `(?:a?\b){0,3}` = `(?:a\b){0,3}`;
  `(?:a?){0,4}` = `a{0,4}`; `(?:\b|a){1,3}` = `(?:\b|a{1,3})`;
  `(?:a|\B){1,3}` = `(?:\B|a{1,3})`; `(?:a?\b){1,2}` =
  `(?:\b|(?:a\b){1,2})`; `(?:\b|a){2,4}` = `(?:a{2,4}|\ba?|a\b)` (union) =
  `(?:a{2,4}|a?\ba?)` (short); `(?:\b|a){3,3}` =
  `(?:a{3}|\ba{0,2}|a\ba?|aa\b)`; `(?:\b|a){2,}` = `(?:a{2,}|a?\ba?)`;
  `(?:a?\b){2,}` = `(?:(?:a\b){2,}|(?:a\b)?\b(?:a\b)?)`; `(?:\b|a){3,4}` =
  `(?:a{3,4}|a{0,2}\ba{0,2})` (short form valid: `4 ≥ 2·3 - 2`);
  `(?:a?){3,5}` = `a{0,5}`; `(?:\b|[a ]){3,3}` = union form;
  `(?:\b|[a ]){2,}` = `(?:[a ]{2,}|[a ]?\b[a ]?)`.

Deliberately wrong variants, each found different (9):

| Original | Wrong form | Differs on |
|---|---|---|
| `(?:a\|\B)+` | `a*` | `(..)` on `b` |
| `(?:a?\b)*` | `a*` | `^(..)$` on `aa` |
| `(?:\b\|a){2,}` | `a*` | `(..)` on `""` |
| `(?:\b\|a){2,}` | `(?:\b\|a)a*` | `(..)\B` on `baa` |
| `(?:\b\|a){2,4}` | `a{0,4}` | `(..)` on `""` |
| `(?:\b\|a){2,4}` | `(?:\b\|a{2,4})` | `(..)\B` on `aa` |
| `(?:\b\|[a ]){3,3}` | short form `[a ]{3}\|[a ]{0,2}\b[a ]{0,2}` | `^(..)$` on `aa a` |
| `a*` | `a{0,3}` | `^(..)$` on `aaaa` |
| `(?:\b\|a)*` | `a{0,3}` | `^(..)$` on `aaaa` |

(With body `a`, the short form of `{3,3}` happens to be equal: `\b` cannot
hold between two `a`. The body `[a ]` exposes it.)

## Step 2: reference rewrite of the HIR

`zw_rewrite fuzz N` generates patterns from a grammar (leaves `a`, `b`,
`[a ]`, space, `\b`, `\B`, `^`, `$`, `(?m:^)`, `(?m:$)`, `\b{start}`,
`\b{end}`, empty; concatenation, alternation, and 16 quantifiers from `?` to
`{4,5}` and `{3,}`; depth 4), rewrites every repetition whose body has a
zero-width path (the plan's `repeat`, applied to the whole pattern in
`hir_optimize`'s place), prints the result (wrapping a repetition of a
repetition in a group: regex-syntax prints it as `X+?`, which reads back as
a lazy `+`), and checks:

- the rewrite against the original with the regex crate, in 20 contexts
  (`{"", ^, \b, a, space}` × `{"", $, \b, a}`), on every haystack up to 5
  bytes over `a b _ space \n` (3,906);
- the invariant (no repetition body with a zero-width path);
- with rethoc on `21d835a`, counters kept: the original's zero-width cycle
  rejection gone, and compiled control against the regex crate when
  admitted;
- compile errors and engines lost or gained in both configurations.

Results (`reference-fuzz.txt`), 3,000 rewritten patterns per form:

| | Short form where valid | Union form only |
|---|---|---|
| generated | 7,013 | 7,154 |
| all equal to the original, invariant holds | yes | yes |
| zero-width cycle rejections (counters kept) | 1,110 → 0 | 1,146 → 0 |
| compiled control checked | 2,650 | 2,610 |
| over the `4n + 32` node budget, left as written | 32 | 50 |
| HIR node ratio: median, p90, max | 0.87, 1.59, 8.57 | 0.86, 1.84, 7.22 |
| new compile errors | 0 | 0 |
| engines lost | Tier 1: 12 | Tier 1: 10, Tier 2: 1 |

The engines lost are why the plan rewrites in the builder (plan 3.9).
`zw_rewrite corpus` rewrote 2 ET patterns and 1 CRS pattern (all a `?` over
a body that can match empty) and changed no admission or eligibility.

Without a budget, the reference rewrite reached 27× (short form,
`(?:(?:(?:\b{start}a){0,3}){3,4}){4,5}`, 6 → 163 nodes) and 35× (union,
`(?:(?:(?:(?m:$)|(?m:^)|)(?:^|(?m:^))(?:b){0,}){3,}){3,4}`, 12 → 419); see
plan 4.6.

## Step 3: the prototype in the builder

`zw_builder N [seed]` generates `N` patterns from the same grammar and
builds each twice, with the prototype's rewrite on and off
(`ZERO_WIDTH_REWRITE`), in three configurations: default; counters kept
(`max_unroll_states: 0`); counters kept and `decompose_unbounded`. Grouped
and compiled control are forced on so their admission is reported. For a
pattern whose NFA or engines change, every engine of the rewritten build
(the automatic matcher, tiers 0 to 4 when eligible, grouped, compiled
control) is run on every haystack up to 5 bytes, whole and split in two,
against the regex crate. Tier 0 (the NFA simulation) must agree: it checks
the rewritten NFA itself. Another engine that disagrees while tier 0 agrees
has a bug of its own, recorded with whether the build without the rewrite
had the engine and the same wrong answer (plan section 10).

Final prototype, `8n + 64` budget, two seeds of 10,000
(`builder-fuzz-seed1.txt`, `builder-fuzz-seed2.txt`):

| | Default | Counters kept | Counters kept, decomposed |
|---|---|---|---|
| NFA changed | 1,265 + 1,240 | 2,069 + 2,061 | 2,071 + 2,066 |
| zero-width cycle rejections | 2,558 → 102 | 3,217 → 25 | 3,363 → 39 |
| NFA state bytes over changed patterns | +25% | +28% | +22% |
| new compile errors | 0 | 0 | 0 |
| engines lost | none | none | none |
| grouped gained | 4,952 | 6,564 | 6,746 |
| compiled control gained | 2,476 | 3,279 | 3,368 |
| Tier 1 gained | 483 | 109 | 52 |

Tier 0 agreed on every run; the other engines ran about 296 million times.
Before the guard (`builder-fuzz-unguarded-*.txt`): 91 zero-width cycle
rejections left in the default configuration (the guard keeps 11 more builds
without the rewrite), 25 and 39 in the others, and 12 Tier 1 losses in the
default configuration,
e.g. `(?:(?:(?:(?:$|$|b)){2,}){2,4})+`,
`(?:(?:(?:^|\B|\b{end})){2,4}(?:a)*(?:[a ]|(?m:$))(?: )?){2,}`,
`(?:^|(?:(?:b|\b{start}|[a ])|(?:(?m:^)|b)|(?:a| |(?m:$)))|(?m:^))(?:(?:(?:$| )){3,3}){3,}`.
A first version of the guard still lost 3 of the 9 of seed 1: only one of
the two counter paths (`emit_repetition`, `emit_bounded_repetition`) marked
the build as rewritten (plan 5.2).

Budget sweep, 3,000 patterns (`budget-*.txt`): see plan 4.6.

Corpora (`corpus-builder.txt`): ET Open 5,410 patterns, Snort 633, CRS
303, default and counters kept: no NFA changed, zero-width cycle
rejections 0 → 0, compile errors equal (32, 8, 18 before and after), no
engine or automatic selection change.

## Step 4: existing tests

`cargo test --release -p rethoc-engine --lib` with the prototype
(`lib-tests.txt`): see plan 7.1 for the list and the changes. The
match-table tests check matching before their pinned sizes, so a size
failure means matching passed. For the five that stop at their declared
tier, the tier assertion was softened locally (not in the patch): all five
then fail only on their pinned size, so their matching passes too.

Before the estimate change of plan 5.3, the same 16 tests failed, four of
them on the estimate check instead (`^a{2,5}(?:b|\b|\B)*$`: estimated 13,
built 9; `^x(a{0,2})+y$`: 8 and 7; `(e*){2,}d`: 6 and 3;
`^y{4,30}((x| *| +))*$`: 39 and 38).

## Engine bugs found

`engine-bug-repros.txt` runs the minimal repros of plan section 10 through
`zw_debug`. Fuzz examples (each with tier 0 right):

Tier 4, eligible only with the rewrite, chosen automatically:

- `(?:(?:(?:b|^)){0,3}){3,3}(?:$(?m:^)){1,3}(?:^|b)` on `""`: false, want true
- `(?:(?:(?: ^|(?:a){1,3})|(?:[a ]|$^))){2,3}` on `""`: false, want true

Tier 3, newly eligible with the rewrite:

- `(?: )+$\B(?:(?:^| )(?:(?m:$))*){1,2}` on `" "`: true, want false
- `(?:\b{start}|(?:[a ]){3,}a |(?:[a ]){1,2})(?:[a ]\b{start}^(?:[a ]|$|[a ])|(?:(?m:$)(?m:$)){1,}|(?:(?:$|a)){3,3})` on `a ab`: true, want false
- `(?:a|$|\b{start})^a (?:(?:(?:\b{end}| )){4,5}|(?:$){3,3}|(?:(?:(?m:^)|b|\b)){4,5})b` on `a b`: false, want true

Tier 3, the same wrong answer without the rewrite:

- `(?:(?:|$|(?m:$))(?:a|\b)(?:\B|(?m:^)|(?m:$)))+(?:(?:(?:\b{end}){0,3}|(?:^|$)|(?:b){2,})|\b{start}(?m:^)(?m:^)a(?:[a ]){1,2}|(?:(?:b){0,}){0,})` on `a `: false, want true
- `(?:(?:b|a|)(?:\b{start}|\B)){1,}b(?:b(?m:^)){2,}(?:\b\b{start}[a ]|\b{end}|(?:){3,4})` on `bbb`: true, want false
- `(?:$){2,4}(?:(?:$|b))*(?:(?:b){0,3}|(?m:$)(?m:^)|(?m:^)\B)\b{start}\b{end}` on `""`: true, want false

Tier 3, right without the rewrite and wrong with it (tier 0 right in both):

- `(?:(?:^|b\b{start}|(?:a){3,4})(?:a){3,}|(?:(?:$| ))*(?:\b{start}|a|b)(?m:^)\b{start}\b{start}|(?:\b{end}){1,}(?:[a ])* a)` on `a`: false, want true

All with counters kept. The full lists are in the fuzz outputs.

## What remains unverified

- The implementation itself: the prototype is evidence for the design, the
  implementation must pass the plan's section 7 on its own.
- Patterns outside the grammar's alphabet and depth, and haystacks longer
  than 5 bytes, except through the proof.
- CRLF assertions (`(?R)`): not in the grammar. The proof covers them (they
  are position tests); the counting tiers exclude them anyway.
- The CLI fuzz and sweep batches (plan 7.5).
