//! Criterion benches for the prefilter searches called the way a scan
//! loop calls them: find the next candidate, step past it, search again.
//!
//! On uniformly random bytes, a class of `k` byte values occurs every
//! 256 / k bytes on average, so `k` sets the length of each skip, from
//! 256 bytes down to 4.  The range search and the class table look for
//! the same contiguous class, so they find the same candidates and
//! differ only in what a call costs.  Throughput is bytes scanned.
//!
//! Run with: `cargo bench --bench prefilter_skip`

use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

use rethoc_engine::memclass::{MemclassTable, memclass};
use rethoc_engine::memrange_simd;

/// Large enough that the branch predictor cannot learn the haystack:
/// over 64 KiB it learned the skip lengths and halved the mispredictions
/// a call pays at 16 byte values; from 1 MiB on they stay flat.
const SIZE: usize = 1024 * 1024;

/// The class is `LO..LO + k`.
const LO: u8 = 0x20;

fn haystack() -> Vec<u8> {
    let mut state: u32 = 0x9E37_79B9;
    (0..SIZE)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect()
}

/// Count the candidates in `hay`, one search per candidate.
#[inline(always)]
fn count(hay: &[u8], find: impl Fn(&[u8]) -> Option<usize>) -> usize {
    let mut i = 0;
    let mut found = 0;
    while let Some(offset) = find(&hay[i..]) {
        found += 1;
        i += offset + 1;
    }
    found
}

fn bench_skip(c: &mut Criterion) {
    let hay = haystack();
    let mut group = c.benchmark_group("prefilter_skip");
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Bytes(SIZE as u64));
    for k in [1u8, 2, 4, 8, 12, 16, 24, 32, 48, 64] {
        let (lo, hi) = (LO, LO + k - 1);
        let table =
            MemclassTable::from_set(&std::array::from_fn(|b| (lo..=hi).contains(&(b as u8))))
                .expect("a range fits in a class table");
        let expected = hay.iter().filter(|&&b| (lo..=hi).contains(&b)).count();
        assert_eq!(count(&hay, |h| memrange_simd(lo, hi, h)), expected);
        assert_eq!(count(&hay, |h| memclass(&table, h)), expected);

        group.bench_with_input(BenchmarkId::new("memrange", k), &hay, |b, hay| {
            b.iter(|| count(black_box(hay), |h| memrange_simd(lo, hi, h)))
        });
        group.bench_with_input(BenchmarkId::new("memclass", k), &hay, |b, hay| {
            b.iter(|| count(black_box(hay), |h| memclass(&table, h)))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_skip);
criterion_main!(benches);
