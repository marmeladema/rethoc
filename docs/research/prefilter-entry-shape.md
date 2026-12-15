# Prefilter entry shape: memrange vs memclass

Investigation done 2026-12-14 against main at 63afaa8 ("Class tables for start sets beyond eight bytes"). Host: Intel Core i5-4460 (Haswell, AVX2). Every timing is pinned to core 3 and uses a non-incremental build with a private target dir. The probes and the patch are in [`prefilter-entry-shape/`](prefilter-entry-shape/); this note keeps their results, which are specific to that machine.

## Question

Two observations from the class-table work (PR #45) looked like they might share one cause:

1. **memrange entry at mid density.** In the Tier 1 probe, memrange (the Range prefilter) was 10–17% slower than the class table for 8–20 byte values.
2. **memclass has no inline first-vector check.** memrange checks its first 16 bytes inline and memclass does not. memrange was 9–21% faster at 32–48 values.

Goal: find out whether both come from one per-call cost, and settle on one entry shape for both searches.

## Answer

**Yes, it is the same thing: how a search makes its first decision.**

- An inline check saves instructions per call (about 24 vs about 46), which pays off only when skips are 4–8 bytes, where the prefilter barely beats no prefilter.
- The size of the first check determines where an extra, unpredictable branch lands. memrange's 16-byte check is close to a coin flip at skips of about 8–30 bytes, and adds about 0.3 mispredictions per call there.

The best shared shape is the one memclass (and NEON memrange) already has: an inlined feature check, then one out-of-line AVX2/SSE2 scan whose first decision covers 32 bytes. Recommendation: drop x86 memrange's inline 16-byte check (see "Recommendation" below).

## Measurement pitfall: the predictor learns small haystacks

The first Criterion bench (`benches/prefilter_skip.rs` with 64 KiB of random bytes) said memrange beats memclass **at every density**. That contradicted the Tier 1 probe, which uses 1 MiB.

The cause is that the branch predictor learns a repeated 64 KiB haystack. memrange at k=16, mispredictions per call by haystack size:

| haystack | miss/call | cycles/call |
|---|---|---|
| 64 KiB | 0.21 | 29.7 |
| 256 KiB | 0.41 | 35.6 |
| 1 MiB | 0.45 | 36.7 |
| 4 MiB | 0.46 | 37.0 |
| 16 MiB | 0.45 | 38.1 |

The values stay flat from 1 MiB, so the bench now uses `SIZE = 1024 * 1024`.

## Setup

- **Data:** LCG random bytes (seed `0x9E37_79B9`, `state = state * 1664525 + 1013904223`, byte = `state >> 24`). The class is `0x20 .. 0x20 + k`, so a candidate appears every 256/k bytes on average.
  - k=1 gives a 256-byte skip, k=16 a 16-byte skip, k=64 a 4-byte skip.
- **Skip loop:** `while let Some(o) = find(&hay[i..]) { i += o + 1 }`. This is how a scan loop calls the prefilter.
- **Per-call counters:** `perf stat -e instructions:u,branches:u,branch-misses:u,cycles:u`, divided by the number of calls.

## Per-call cost, current code (4 MiB haystack)

From `perfcall.sh` at 4096 KiB:

| k | memrange ins | br | miss | cyc | memclass ins | br | miss | cyc |
|---|---|---|---|---|---|---|---|---|
| 1 | 139.3 | 27.7 | 1.03 | 72.1 | 164.9 | 25.2 | 1.03 | 79.7 |
| 2 | 94.9 | 19.0 | 1.08 | 58.9 | 106.2 | 17.0 | 1.06 | 64.2 |
| 4 | 69.0 | 14.0 | 1.08 | 52.9 | 75.8 | 12.8 | 1.11 | 59.1 |
| 8 | 51.0 | 10.5 | 0.85 | 45.9 | 58.8 | 10.6 | 0.68 | 48.6 |
| 12 | 42.5 | 8.7 | **0.66** | 42.8 | 52.7 | 9.9 | **0.36** | **39.6** |
| 16 | 37.1 | 7.5 | **0.45** | 38.0 | 49.7 | 9.5 | **0.20** | **34.8** |
| 24 | 31.0 | 6.1 | 0.23 | 30.1 | 47.5 | 9.3 | 0.06 | 30.0 |
| 32 | 27.7 | 5.2 | 0.12 | 25.8 | 46.7 | 9.2 | 0.02 | 28.1 |
| 48 | 24.7 | 4.5 | 0.04 | 22.1 | 46.4 | 9.2 | 0.00 | 26.9 |
| 64 | 23.7 | 4.3 | 0.01 | 21.0 | 46.4 | 9.2 | 0.00 | 26.7 |

memclass runs about 12 more instructions per call yet takes fewer cycles at k=12–24, because it mispredicts less.

At 64 KiB, the same probe and the 64 KiB Criterion bench showed memrange ahead at every density; that was the predictor learning the input.

## Mechanism

### Mispredictions

Each "is there a hit in this chunk?" branch costs about `min(q, 1−q)` mispredictions per call, where `q = 1 − (1 − k/256)^W` is the chance of a hit in a chunk of W bytes. On top of that, the scan loop's exit costs about one misprediction per call when skips are long.

| | first decision | q at k=16 | predicted miss | measured |
|---|---|---|---|---|
| memrange | 16 B inline (SSE2), then 32 B (AVX2) | 0.64, then 0.87 | 0.36 + 0.05 ≈ 0.41 | 0.45 |
| memclass | 32 B (AVX2) | 0.87 | ≈ 0.13 | 0.20 |

A W-byte first check puts its 50/50 point at `k ≈ 256 · (1 − 0.5^(1/W))`. That is k ≈ 11 for W=16 and k ≈ 5.5 for W=32. At k ≈ 5.5 the loop-exit misprediction (about 1 per call) dominates anyway, so the extra decision costs little there. At k ≈ 11 it costs about 0.3–0.4 mispredictions per call. **That is item 1.**

### Fixed instruction cost (item 2)

memclass's first-vector hit path costs about 46 instructions:

- **Caller (about 20):** the `std_detect` cache load, test and branch; spills forced by the call; the call itself; result unpacking.
- **Callee `memclass_avx2` (about 22):** two length branches (`< 32`, `< 16`), two `vbroadcasti128` of the tables plus the 0x0F constant, an 8-op test (where memrange needs 4: max, min, cmpeq, movemask), `not` + `tzcnt`, and `vzeroupper` before `ret`.

memrange's inline 16-byte hit is about 24 instructions.

These instructions only matter at high density (k ≥ 32), where branches are predictable. Even there, each call is mostly bound by latency: the next load address depends on the previous `tzcnt` through `i += o + 1`. So the instruction count matters less than the length of the path from the load to the branch.

memclass cannot get an inline check anyway: `pshufb` needs SSSE3, which is not in the x86_64 baseline, so the test must live in a `#[target_feature]` function.

## Variants tried (memrange, non-inverted, in the probe crate)

Source: `skip-probe/src/variants.rs`.

- `memrange`: current code (16-byte inline SSE2 check, then out-of-line AVX2 on the rest).
- `r0`: no inline check. Inlined feature check, then out-of-line AVX2/SSE2. This is memclass's shape.
- `r32`: inline 32-byte check made of two SSE2 vectors, with `a | b << 16` and one branch, then out-of-line AVX2 from byte 32.

Per-call cycles, 4 MiB haystack:

| k | memrange | r0 | r32 | memclass |
|---|---|---|---|---|
| 1 | 72.7 | **69.3** | 74.7 | 78.8 |
| 2 | 59.5 | **56.4** | 60.8 | 63.2 |
| 4 | 53.4 | **51.8** | 54.8 | 58.1 |
| 8 | 45.8 | **44.3** | 47.6 | 48.8 |
| 12 | 42.7 | **35.9** | 38.2 | 39.6 |
| 16 | 42.1 | **31.4** | 32.5 | 34.9 |
| 24 | 30.2 | **26.9** | 27.8 | 30.0 |
| 32 | 25.9 | **25.0** | 26.0 | 28.0 |
| 48 | **22.1** | 24.0 | 25.1 | 26.9 |
| 64 | **21.0** | 23.7 | 24.9 | 26.7 |

- `r32` removes the misprediction peak (miss 0.15 at k=16, as low as `r0`) and uses the fewest instructions (29–34). It still loses to `r0` in cycles at every k, because of the longer path from load to branch (two loads, shift, or).
- `r0` vs `memclass` differs by about 6 instructions and about 3 cycles. That is the cost of the class test, not of the entry.

## End to end: Tier 1

Source: `tier1-probe.rs`. It is appended temporarily to `rethoc-engine/src/prefilter.rs` and run as `prefilter::probe::probe_threshold`.

- **Setup:** pattern `[\x20-\x{20+k-1}]\x00\x01\x02`, 1 MiB random haystack, best of 15, GB/s. The probe overrides `re.prefilter` to compare None, Memclass and Range on the same compiled DFA.
- **Builds:** one with the current memrange, one with `memrange-r0.patch`.
- **Runs:** two alternating rounds, which agree within about 1%.

| k | none | class | range now | range r0 | r0 vs now |
|---|---|---|---|---|---|
| 1 | 0.49 | 10.13 | 10.72 | 10.94 | +2% |
| 2 | 0.49 | 6.16 | 6.21 | 6.42 | +3% |
| 4 | 0.49 | 3.44 | 3.43 | 3.50 | +2% |
| 6 | 0.49 | 2.49 | 2.49 | 2.53 | +2% |
| 8 | 0.49 | 2.17 | 2.03 | 2.23 | **+10%** |
| 12 | 0.49 | 1.80 | 1.51 | 1.88 | **+25%** |
| 16 | 0.49 | 1.54 | 1.33 | 1.63 | **+23%** |
| 20 | 0.49 | 1.33 | 1.23 | 1.42 | **+15%** |
| 24 | 0.49 | 1.16 | 1.13 | 1.24 | +10% |
| 32 | 0.49 | 0.89 | 0.96 | 0.94 | −2% |
| 48 | 0.49 | 0.59 | 0.69 | 0.61 | −12% |
| 64 | 0.49 | 0.43 | 0.51 | 0.45 | −12% |

These follow the skip-loop results closely.

- With `r0`, the Range prefilter is at least as fast as the class table at every k.
- The current inline check wins only at 48–64 values. There, any prefilter is about even with no prefilter (0.43–0.51 vs 0.49 GB/s).

## Why the loss region matters less

- **Reachable densities:** `select` picks Range only for more than 8 values spanning less than 16, so 9–16 values. On uniform data that is k = 9–16, right where `r0` gains 10–25%.
- **Where the loss shows:** densities past k = 32 for a Range need skewed input, for example `\d` over digit-heavy text. That is also where a prefilter barely pays at all.
- **Better fix for that regime:** a run-time back-off, as in Hyperscan (`BAD_ACCEL_DIST 4`, `SMALL_ACCEL_PENALTY 8`, `BIG_ACCEL_PENALTY 32`). It handles that case better than tuning the entry shape.

## Recommendation

Make x86 `memrange` take memclass's entry shape (`memrange-r0.patch`):

- Remove the inline 16-byte check from `imp::memrange`.
- Keep `#[inline(always)]` so the feature check stays inlined.
- Dispatch the whole haystack to `memrange_avx2` / `memrange_sse2`.
- Leave NEON as it is: `memrange` and `memclass` there already use one out-of-line call with no inline check.

When applying it for real:

- Rewrite the comment above `imp::memrange`. It currently justifies `#[inline(always)]` by the inline check; the remaining reason is to keep the feature-check branch in the caller.
- Check for unused items. `memrange_fallback` may no longer be referenced from `imp::memrange`; `memrange_sse2` still calls it for inputs under 16 bytes.
- Do not add an inline check to memclass. It is impossible without SSSE3 in the baseline, and it would only help where the prefilter barely pays.

### Expected costs and checks before pushing

- **Callgrind gate** (`scripts/perf.py gate` vs main): it will report more instructions per call wherever a Range prefilter runs at high density (about 24 → 40 per call in isolation). Fewer cycles despite more instructions is the expected result; justify it with wall-clock numbers. The reverse also happens: the same instruction count can be slower on the clock (AGENTS.md, Benchmarks).
- **Wall clock** (`scripts/perf.py wall`): Criterion cases that use a Range prefilter.
- **Not measured yet:** Tier 2 (`find_in_prefix`, then `find`) and grouped_nfa (`exact.rs` / `bitmap.rs` call `Prefilter::find`). Both should behave like the skip loop, but check them.
- **Bench:** `cargo bench --bench prefilter_skip` (1 MiB) before and after.
- Tier 3 is broken; leave it alone.

## Follow-ups not started

- A Hyperscan-style run-time back-off for prefilters that rarely skip far.
- A consumer for the inverted searches (run acceleration).
- Prefilters for patterns that start with an assertion (3,479 of 6,188 corpus patterns get none today).

## Files

In [`prefilter-entry-shape/`](prefilter-entry-shape/):

| file | contents |
|---|---|
| `skip-probe/` | standalone probe crate (its own workspace): `skip-probe <memrange\|memclass\|r0\|r32\|none> <k> <reps> [KiB]` runs the skip loop and prints the number of calls; `src/variants.rs` holds the `r0` and `r32` entry shapes |
| `perfcall.sh` | per-call `perf stat` counters for the probe: `perfcall.sh BIN VARIANT KIB K...` |
| `tier1-probe.rs` | Tier 1 and corpus probe module, `#[ignore]` tests, to append to `rethoc-engine/src/prefilter.rs` |
| `memrange-r0.patch` | the recommended change, against 63afaa8 |

The Criterion bench `rethoc-engine/benches/prefilter_skip.rs` runs the same skip loop over 1 MiB.

## Reproducing

Per-call counters at 4 MiB (`perf stat` needs `kernel.perf_event_paranoid` at 2 or below):

```sh
cd docs/research/prefilter-entry-shape/skip-probe
CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=$PWD/../../../../target/skip-probe cargo build --release
bin=../../../../target/skip-probe/release/skip-probe
for v in memrange r0 r32 memclass; do
  ../perfcall.sh $bin $v 4096 1 2 4 8 12 16 24 32 48 64
done
```

Tier 1 probe, from `rethoc-engine/` (restore the sources afterwards):

```sh
cat ../docs/research/prefilter-entry-shape/tier1-probe.rs >> src/prefilter.rs
# for the r0 build: patch -p2 < ../docs/research/prefilter-entry-shape/memrange-r0.patch
CARGO_INCREMENTAL=0 cargo test --release --lib --no-run   # note the rethoc_engine test binary
taskset -c 3 <binary> --ignored --exact prefilter::probe::probe_threshold --nocapture
git checkout src/prefilter.rs src/memrange.rs
```

`PROBE_TAIL` replaces the `\x00\x01\x02` tail of the probe pattern.
