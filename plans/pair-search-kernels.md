# Pair search kernels for literal prefilters

Status: steps 1, 2 and 4 done (2026-12-21), step 3 open (needs an
aarch64 machine). Written against `8fd32a5` (2026-12-20).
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
#[repr(C, align(32))]
pub struct MaskedPair {
    splats: [[u8; 32]; 4], // first mask, first value, second mask, second value
    distance: u8,          // 1..=MAX_PAIR_DISTANCE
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

`MaskedByte::new(mask, value)` returns `None` unless `value & !mask == 0`
(otherwise no byte passes) and the mask is not zero (otherwise every byte
passes and the test is useless). `MaskedPair::new` returns `None` for a
distance outside `1..=MAX_PAIR_DISTANCE`; `first()`, `second()` and
`distance()` give the tests back.

The pair keeps each mask and value repeated over a 32-byte vector (160
bytes with the alignment), so that a call loads them instead of
broadcasting four bytes: +3% on 64-byte windows, nothing on long inputs.
Decided with the user on 2026-12-21 against keeping the struct at three
bytes. `MaskedByte::exact(byte)` and
`MaskedByte::ascii_caseless(letter)` build the two common cases.

`MAX_PAIR_DISTANCE` is 15. A caller steps up to `distance` bytes at the
end of each chunk, and the analysis that will choose the positions looks
at most 16 bytes into a match. The constant is the one place to change
if that analysis wants more.

### Kernel

The shape of `memrange_pair`, with its range test replaced:

- **AVX2**, for at least 32 + `distance` bytes: two unaligned loads, at
  `p` and `p + distance`; each is ANDed with its mask and compared for
  equality with its value; the two results are ANDed and moved to a bit
  mask. Two vectors per iteration, ORed for one movemask and one branch
  (+7% over one vector per iteration, although `memchr`'s loop is not
  unrolled). The last full vector overlaps the one before it.
- **The last `distance` positions**, whose second byte is missing: the
  first test alone, on the vector that ends at the end of the haystack
  (the second load of the final pair, reused), masked to those positions.
  The lane mask comes from a 33-entry table of `u32::MAX << s`: the shift
  by a variable compiled to `shr cl; shl cl`, three uops each on Haswell,
  and the table was +9% on 64-byte windows.
- **SSE2** for what AVX2 does not take, with the same structure but one
  vector per iteration.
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

Whether an exact pair deserves a loop of its own without the two ANDs
was decided by the bench: it does on throughput, and was not taken (see
"Alternative: two loops" below).

### Measured (step 2)

Bench host, `bench-mode on`, `taskset -c 3`, GiB/s, one run
(`target/compare/pair-kernels/step2-final2.txt` and `step2-w64-r*.txt`,
experiments and their logs alongside, summary in `FINDINGS.md`).
`packed_pair` is `memchr`'s; `packed_pair_tail` adds the check of the
last `distance` bytes for the first byte, which a streaming caller of the
packed pair needs: it has the contract of `memmask_pair`, and its hits on
this text (below the packed pair's minimum length the bench searches
with `memmem`, which stops at whole needles only).

| `foobar`, positions 0,1 | no_hit | windows 1500 | windows 64 | skip |
|---|---|---|---|---|
| `packed_pair` | 26.65 | 19.57 | 10.00 | 22.34 |
| `packed_pair_tail` | 26.66 | 18.48 | 6.41 | 22.10 |
| `memmask_pair` exact | 23.50 | 17.77 | 7.63 | 20.21 |
| `memmask_pair` either case | 23.50 | 15.43 | 6.88 | 17.25 |

Positions 0,3 (distance 3) give the same loop numbers; at 64-byte windows
the packed pair with the tail check does 5.74 and `memmask_pair` 7.20.

- Against the raw packed pair: 0.88 with no hit, 0.91 in 1500-byte
  windows, 0.76 in 64-byte ones. Against the packed pair with the tail
  check: 0.88, 0.96, 1.19 (1.25 at distance 3).
- The masked loop is 21 fused uops per 64 bytes and takes about 8 cycles
  on the 1 MiB text, which sits in L3: it is not issue-bound, and no
  cheaper masked test was found.
- In 64-byte windows, the test of the last `distance` positions costs
  about 11 points of the ratio (measured by leaving it out), the ANDs
  about 8.
- Either case equals exact with no hit and on `dense`; in windows and
  `skip` it is 0.85 to 0.90 of exact because the text holds four times as
  many candidates (`f`/`F` then `o`/`O`), each a return to the caller.
- The literal haystacks of the bench start on a cache line: as plain
  `Vec`s, the packed pair's no_hit moved between 23.6 and 26.7 from one
  run to the next with the same code.

### Alternative: two loops

Recorded at the user's request (2026-12-21), not implemented. A second
AVX2 loop without the two ANDs, taken when both masks are `0xFF` (one
more branch per call), with everything else as above (the measured
build also merged the final pair and the last positions into one branch,
which changed nothing beyond the noise for the masked loop). Measured
in the same runs as the masked kernel's experiments (`exp-f`, `exp-g`):

| | no_hit | windows 1500 | windows 64 |
|---|---|---|---|
| exact, AND-free, vs raw packed pair | 1.09 | 1.10 | 0.85 |
| exact, AND-free, vs packed pair + tail check | 1.09 | 1.15 | 1.24 |
| either case (masked) vs AND-free exact | 0.81 | 0.83 | 0.92 |

It meets acceptance 1 as first written on long inputs, but not on
64-byte windows, and either case then falls outside acceptance 2. The
single masked loop was chosen: one kernel to keep and to port, the same
cost with or without case, and ahead of the packed pair once it has the
contract of section 3. Worth reopening if exact literals turn out to
dominate the corpora's prefilters and long inputs matter most.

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

As built (step 4): `memclass_pair_at` checks the distance (a panic
outside `1..=MAX_PAIR_DISTANCE`), calls `memclass_pair` at distance 1, and
otherwise runs kernels of its own, the structure of `memmask_pair` with
the bucket lookups of `memclass_pair` (not unrolled, as `memclass_pair`
is not). `memclass_pair` itself is unchanged, which keeps acceptance 3 a
question of code placement only. Measured in the same run (GiB/s):

| | no_hit | windows 1500 | windows 64 | skip |
|---|---|---|---|---|
| `memclass_pair` on positions 0,1 | 14.42 | 10.88 | 6.36 | 11.96 |
| `memclass_pair_at` on 0,1 | 14.40 | 10.77 | 5.54 | 11.92 |
| `memclass_pair_at` on 0,3 | 14.43 | 10.64 | 4.84 | 11.92 |
| `memclass_pair` on the keywords' first two bytes | 14.41 | 7.87 | 4.58 | 8.43 |
| `memclass_pair_at` on their first and third (`_02`) | 14.43 | 7.34 | 3.43 | 8.13 |

At a distance the loop costs what it costs at distance 1; in 64-byte
windows the test of the last `distance` positions costs as it does for
`memmask_pair`. Calling `memclass_pair_at` at distance 1 costs 13% in
64-byte windows over `memclass_pair` (the check of the distance and the
branch, per call), so a caller fixed at distance 1 calls
`memclass_pair`.

`memclass_pair` has no NEON path today (it is scalar on aarch64). This
plan does not add one; a caller that needs sets on aarch64 will say so.

## 5. Tests

For each kernel, against its scalar reference:

- Every haystack length from 0 to 100, at every start offset from 0 to 31
  within a buffer, for every distance from 1 to 15.
- A hit planted at each position in turn; a first byte alone in each of
  the last `distance` positions (reported) and before them (not
  reported); a second byte alone (not reported). On every length to 100
  and on lengths around 128 + `distance`, where the two-vector AVX2 loop
  of `memmask_pair` runs a second time.
- Tests that zero passes, on haystacks without zero: the lanes past the
  end of a short haystack are zero and must never be reported.
- For `memclass_pair_at`, tables on bytes from 0x80 as well as ASCII
  ones: their lookups take another path through the nibble tables.
- Masks: exact, either case, and a mask with several cleared bits.
- Each path called directly as well as through the dispatch (byte loop,
  partial vector, SSE2, AVX2 when the CPU has it, NEON), as the tests of
  `memrange_pair` do.
- A proptest over haystacks drawn from four bytes per test or table: a
  pair's first and second bytes, another first byte and a byte that
  begins nothing, so that candidates are dense and partial hits are
  common.

For `memclass_pair_at` at distance 1: equal to `memclass_pair` on the
same inputs.

No cargo-fuzz target: a kernel has no state, and the cases above cover
every length and alignment a vector path distinguishes.

The first version of these tests stopped at 100 bytes, drew the proptest
haystacks from one alphabet for every test, and had no test passed by
zero. A review on 2026-12-21 found five one-line kernel bugs they let
through (a lost offset after the first two-vector iteration, the
low-nibble mask of the AVX2 lookup on bytes from 0x80, the padding mask
of the short path in both kernels); the items above catch all five.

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
  (`find_prefilter`), as references, the packed pair also with the check
  of the last `distance` bytes a streaming caller adds (`_tail`);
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
   probe). **Restated on 2026-12-21** with the user: the packed pair
   does not report the last `distance` positions, which section 3
   requires; the reference is the packed pair with that check added
   (`packed_pair_*_tail`). Met in both `windows` sizes (0.96, 1.19);
   0.88 with no hit, where the tail check costs the packed pair nothing.
   The 64-byte figure depends on how the reference writes its tail
   check: a review measured 1.10 to 1.20 across three ways of writing it
   (the fastest tests only the last byte, which suits distance 1 only).
   The ratios against the raw packed pair are in section 3.
2. `memmask_pair` in either case is within 10% of the exact one. Met by
   the kernel (equal with no hit and on `dense`); in windows and `skip`
   either case stops four times as often on this text, 0.85 to 0.90.
3. `memclass_pair` at distance 1 is unchanged: its `pair_search` cases,
   and the `compiled_control` cases that run pair scans
   (`scans_alternate`, `word_text`), within noise on aligned builds. Met
   (2026-12-21, `perf.py wall` against `3efd9a0`, 2 rounds,
   `target/compare/pair-kernels/step4-wall.txt`): both `compiled_control`
   cases −0.1%, `memclass_pair` no_hit and skip within 0.3%, short calls
   of 17 to 64 bytes 5 to 9% faster (spread up to 5%: placement).
   `perf.py asm`: `memclass_pair_avx2` and `memclass_pair_ssse3` have the
   same size (133 and 146 instructions), no saved register, no frame.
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
- **An AND-free loop for exact pairs.** The bench shows the two ANDs
  (about 12% of the loop); not taken, see "Alternative: two loops" in
  section 3.
- **NEON for `memclass_pair`.** Left out until a caller needs sets on
  aarch64.
