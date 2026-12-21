# Pair search kernels for literal prefilters

Status: plan, not started. Written against `8fd32a5` (2026-12-20).
First workstream of issue #65 (literal prefilters and scans). It lands on
its own: it adds search functions and their benches, and changes no
engine.

## 1. Scope

Issue #65 needs searches that stop less often than a search for the first
byte of a match. The automaton verifies every candidate, so a search may
report positions that do not match; it must never skip one that does.
Two positions of a literal are enough to make candidates rare, and two
are cheap to test.

In scope:

1. `memmask_pair`, a new kernel: one byte test at a position and one at a
   fixed distance after it, each test being `(byte & mask) == value`.
2. A distance for `memclass_pair`, which tests adjacent bytes only today.
3. Bench rows for both, next to the published searches they are measured
   against.

Out of scope, each a later workstream of the issue:

- Deciding what a pattern's literal is, and which two positions to test.
- Any call from an engine: `Prefilter`, the tiers, compiled control.
- Searches for large literal sets (Teddy; `aho-corasick` is accepted as a
  dependency when that comes, with the limit noted in section 2).
- A distance for `memrange_pair`: a pair of ranges at a distance goes
  through `memclass_pair` until a measurement asks for more.

## 2. Evidence

Measured on the bench host (i5-4460, AVX2) on 2026-12-20, one core, ASLR
off, over the 1 MiB random text of `control_tier1_literal_text` (70
distinct bytes), counting every hit. The probe and its two runs are in
`target/compare/literal-prefilter/` of worktree
`01MAAG8GNPJGJMWZ59SWB70MZS` (`probe/src/bin/search_bench.rs`,
`search_bench.run1.txt`, `search_bench.run2.txt`); the runs agree within
2%.

### Measurements

Throughput in GB/s, by the size of the window each search is given:

| Search for `foobar` | 1 MiB | 1500 B | 64 B |
|---|---|---|---|
| `memchr` on `f` (today's prefilter) | 4.6 | 4.4 | 3.0 |
| `memchr::memmem` | 19.2 | 16.3 | 5.6 |
| `memchr` packed pair, candidates only | 24.0 | 21.4 | 11.1 |
| `memrange_pair` on `f`, `o` | 19.1 | 16.7 | 7.7 |
| `memclass_pair` on `f`, `o` | 12.9 | 11.9 | 7.2 |
| Teddy (`aho-corasick` packed) | 5.6 | 5.4 | 3.9 |

For `select`, `union`, `insert` without regard to case: `memclass` on the
six first bytes (today) 1.2, `memclass_pair` on the twelve pairs 9.3,
Teddy on the 48 literals `regex-automata` searches for 3.5.

What this plan takes from it:

- A candidate search on two bytes beats an exact substring search, most
  of all on short windows.
- `memchr`'s packed pair is the reference a kernel of ours has to reach.
  It takes exact bytes only. In the corpora, single prefix literals
  without regard to case outnumber exact ones two to one (ET Open 853
  against 424, Snort 168 against 85), so exact bytes are not enough.
- `memclass_pair` is the fallback for what a mask cannot express (sets,
  classes), at about half the speed.

Limits of the evidence: the text is uniformly random, which makes any
two-byte pair rarer than in real text, and no haystack in the probe is
adversarial for a pair search. The benches of section 6 add such inputs.
The repository has no realistic haystack, and none is planned.

### Other engines

Read in their sources on 2026-12-21 (default branches, and `memchr`
2.8.4), to see whether the kernels of this plan are established ones.

| Engine | Search | The two bytes | Case and masks |
|---|---|---|---|
| Hyperscan | `vermicelliDoubleExec`, `vermicelliDoubleMaskedExec` (`src/nfa/vermicelli.h`) | adjacent | the masked one tests `(byte & mask) == value` on each byte |
| Hyperscan | `shuftiDoubleExec` (`src/nfa/shufti.h`) | adjacent | two byte classes |
| PCRE2 JIT | `fast_forward_char_pair_simd` (`src/pcre2_jit_simd_inc.h`) | two offsets, at most 15 apart for 8-bit units | two cases per character; one compare when they differ in one bit |
| RE2 | `PrefixAccel_FrontAndBack` (`re2/prog.cc`) | first and last byte of the prefix | exact bytes |
| `memchr` | packed pair (`arch/all/packedpair`) | the two rarest bytes by a fixed frequency table | exact bytes |

That Hyperscan's two bytes are adjacent is read from its end-of-buffer
check; the vector bodies (`vermicelli_sse.h`) were not read.

What this plan takes from it:

- **The test and the end rule of section 3 are Hyperscan's.** Its
  masked double search tests `(byte & mask) == value` on each byte, and
  returns a first byte at the last position of the buffer as a partial
  match.
- **The distance is PCRE2's and `memchr`'s.** PCRE2 caps it at 15 for
  8-bit units (`max_fast_forward_char_pair_offset`), the value of
  `MAX_PAIR_DISTANCE`.
- **A letter in either case costs no second compare elsewhere either.**
  PCRE2 ORs the bit the two cases differ in into the data and compares
  once, which is the mask of section 3 written the other way. That is
  what acceptance 2 of section 6 expects.
- **No kernel confirms its candidate.** RE2 says its search exists "to
  return fewer false positives than memchr(3) alone". Hyperscan's
  single-literal matcher (noodle) confirms with one masked 64-bit
  compare, in its caller.
- **A pair of classes at a distance was found nowhere.** Hyperscan's is
  adjacent, as `memclass_pair` is today; `memclass_pair_at` has no
  reference to be held to but its own distance 1.

Noted for the workstreams this plan leaves out:

- *Which two positions.* Noodle scans for the first two adjacent bytes
  of the literal that differ (`findNoodFragOffset`): a pair of equal
  bytes passes at every position of a run of that byte. `memchr` ranks
  bytes by a frequency table and takes the two rarest. .NET searches up
  to three byte sets at fixed distances (`RegexFindOptimizations.cs`,
  `MaxSetsToUse = 3`), sorted by a quality measure that was not read.
- *A confirm before the automaton.* Noodle's masked compare of up to 8
  bytes, between the search and the first step; worth it only where
  candidates are frequent.
- *Literal sets without regard to case.* Hyperscan's Teddy puts both
  cases of a letter in its nibble masks and does not expand the
  literals (`src/fdr/teddy_compile.cpp`). The packed searcher of
  `aho-corasick` 1.1.5 has no case option, hence the 48 literals of the
  measurement above. The Teddy workstream weighs the dependency against
  that.

Not read: Hyperscan's FDR (large literal sets), Vectorscan, how PCRE2
picks its two offsets, and what `SearchValues<string>` runs in .NET.

## 3. `memmask_pair`

### Contract

```rust
/// Two byte tests, the second `distance` bytes after the first.
pub struct MaskedPair {
    first: MaskedByte,   // (mask, value)
    second: MaskedByte,
    distance: u8,        // 1..=MAX_PAIR_DISTANCE
}

pub fn memmask_pair(pair: &MaskedPair, haystack: &[u8]) -> Option<usize>;
pub fn memmask_pair_scalar(pair: &MaskedPair, haystack: &[u8]) -> Option<usize>;
```

`memmask_pair` returns the smallest `i` such that `haystack[i]` passes
the first test and either

- `haystack[i + distance]` passes the second, or
- `i + distance >= haystack.len()`: the second byte is not in the
  haystack. It may be in the next chunk of a stream, so the position
  cannot be ruled out.

This is the rule `memclass_pair` and `memrange_pair` already follow for
their last byte, extended to the last `distance` positions. It is what
lets a streaming caller search chunk by chunk without keeping bytes.

A test is `(byte & mask) == value`:

- mask `0xFF`: one exact byte;
- mask `0xDF` and an upper-case letter: an ASCII letter in either case;
- any other mask: the bytes that differ from `value` only in the cleared
  bits.

`MaskedByte::new(mask, value)` requires `value & !mask == 0` (otherwise
no byte passes) and a non-zero mask (otherwise every byte passes and the
test is useless). `MaskedByte::exact(byte)` and
`MaskedByte::ascii_caseless(letter)` build the two common cases.

`MAX_PAIR_DISTANCE` is 15. A caller steps up to `distance` bytes at the
end of each chunk, and the analysis that will choose the positions looks
at most 16 bytes into a match. The constant is the one place to change
if that analysis wants more.

### Kernel

The shape of `memrange_pair`, with its range test replaced:

- **AVX2**, for more than 32 + `distance` bytes: two unaligned loads, at
  `p` and `p + distance`; each is ANDed with its mask and compared for
  equality with its value; the two results are ANDed and moved to a bit
  mask. 32 positions per iteration, not unrolled (`memchr`'s is not
  either). The last full vector overlaps the one before it.
- **The last `distance` positions**, whose second byte is missing: the
  first test alone, on one more vector that ends at the end of the
  haystack, masked to those positions.
- **SSE2** for what AVX2 does not take, with the same structure.
- **Up to 16 bytes**: one vector assembled by `simd_load::load_partial`,
  and a second one for `haystack[distance..]`. Below
  `simd_load::PARTIAL_MIN` bytes, the byte loop.
- **NEON** on aarch64, 16 positions per iteration, with the nibble
  packing `memrange_pair` uses to find the first hit.
- **Elsewhere** the byte loop, which is also `memmask_pair_scalar`, the
  reference for tests and benches.

The entry is `#[inline]` and dispatches on length and CPU feature as
`memrange_pair` does. It is not `#[inline(always)]`: the entry of
`memrange` is, and reshaping it moved the code of every scan loop it is
copied into. How a caller inlines the search is the caller's workstream.

Whether an exact pair deserves a loop of its own without the two ANDs is
decided by the bench, not assumed: the ANDs are register operations next
to two loads.

The module is `rethoc-engine/src/memmask_pair.rs`, public like
`memclass_pair` so that the benches can call it.

## 4. A distance for `memclass_pair`

```rust
pub fn memclass_pair_at(table: &MemclassPairTable, distance: u8, haystack: &[u8]) -> Option<usize>;
```

- The table does not change: a bucket is a set of first bytes times a
  set of second bytes, wherever the second byte is read.
- The second load moves from `p + 1` to `p + distance`, and the last
  `distance` positions report on `contains_first` alone.
- `memclass_pair(table, haystack)` stays, as distance 1. Compiled
  control's pair scans call it; it must compile to the loop it has today
  (checked with `scripts/perf.py asm` and the wall cases of section 6).
- `distance` is 1 to `MAX_PAIR_DISTANCE`, as for the masked pair.

`memclass_pair` has no NEON path today (it is scalar on aarch64). This
plan does not add one; a caller that needs sets on aarch64 will say so.

## 5. Tests

For each kernel, against its scalar reference:

- Every haystack length from 0 to 100, at every start offset from 0 to 31
  within a buffer, for every distance from 1 to 15.
- A hit planted at each position in turn; a first byte alone in each of
  the last `distance` positions (reported) and before them (not
  reported); a second byte alone (not reported).
- Masks: exact, either case, and a mask with several cleared bits.
- Each path called directly as well as through the dispatch (byte loop,
  partial vector, SSE2, AVX2 when the CPU has it, NEON), as the tests of
  `memrange_pair` do.
- A proptest over haystacks drawn from four bytes, two of them the
  pair's, so that candidates are dense and partial hits are common.

For `memclass_pair_at` at distance 1: equal to `memclass_pair` on the
same inputs.

No cargo-fuzz target: a kernel has no state, and the cases above cover
every length and alignment a vector path distinguishes.

## 6. Performance evidence

New rows in the `pair_search` bench, on the text of the probe (the
generator of `control_tier1_literal_text`, 1 MiB):

| Group | What it shows |
|---|---|
| `literal/no_hit` | one call over 1 MiB without a candidate: the cost of the loop |
| `literal/windows` | every hit counted in 1500-byte and 64-byte windows taken in turn: the cost of a call |
| `literal/skip` | every hit counted over 1 MiB: the loop plus the stops |
| `literal/dense` | `fxfx…` and random `f`/`x`: the first byte everywhere, the pair never |
| `literal/worst` | `fofo…`: the pair at every other position; `oooo…` for the pair `o`, `o`: at every position |

Searches in each group:

- `memchr` on the first byte, `memchr::memmem` and `memchr`'s packed pair
  (`find_prefilter`), as references;
- `memmask_pair` exact on the same two positions as the packed pair;
- `memmask_pair` with both bytes in either case;
- `memclass_pair_at` on the same pair, and on the twelve pairs of
  `select`, `union`, `insert` in either case.

Method: `scripts/perf.py wall` for anything compared with `main`, both
builds pinned and alternated; `bench-mode status` noted with the
results.

Acceptance:

1. `memmask_pair` exact is at least 0.9 times `memchr`'s packed pair in
   `no_hit` and in both `windows` sizes (24.0, 21.4 and 11.1 GB/s in the
   probe).
2. `memmask_pair` in either case is within 10% of the exact one.
3. `memclass_pair` at distance 1 is unchanged: its `pair_search` cases,
   and the `compiled_control` cases that run pair scans
   (`scans_alternate`, `word_text`), within noise on aligned builds.
4. `literal/worst` is reported, not gated: it is the floor a caller's
   choice of positions has to stay away from.

If 1 cannot be met, the fallback is to keep `memchr`'s packed pair for
exact pairs and ours for the rest. That costs a second dispatch per
architecture in the caller, which is why it is the fallback and not the
plan.

The Callgrind gate does not reach this code (no engine calls it yet, and
compiled control is off by default); it is run once before the last
step is pushed, as for any change under `rethoc-engine/src/`.

NEON can be neither run nor timed on the bench host, and CI runs on
x86_64 only (`ubuntu-latest`). Step 3 therefore needs an aarch64 machine
for its tests as well as for its numbers; until one is at hand it stays
open, and aarch64 uses the byte loop.

## 7. Steps

Each is one pull request, with `cargo test`, `cargo test --release`,
clippy and `cargo fmt --check` passing.

1. **Bench rows and references.** The groups of section 6 with the
   reference searches only. Records the numbers the kernels are held to.
2. **`memmask_pair`, scalar and x86.** The contract, the byte loop,
   SSE2 and AVX2, the tests, its bench rows. Acceptance 1 and 2.
3. **`memmask_pair`, NEON.** The aarch64 path and its tests, run on an
   aarch64 machine (section 6).
4. **`memclass_pair_at`.** The distance, its tests and bench rows.
   Acceptance 3.

Steps 2 and 4 are independent of each other; 3 follows 2.

## 8. Open questions

- **`MAX_PAIR_DISTANCE`.** 15 follows from a 16-byte look into a match,
  which the analysis workstream has not fixed yet. It is also PCRE2's
  cap (section 2).
- **An AND-free loop for exact pairs.** Only if the bench shows the two
  ANDs.
- **NEON for `memclass_pair`.** Left out until a caller needs sets on
  aarch64.
