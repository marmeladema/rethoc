//! Criterion benches for the two-byte searches, `memrange_pair` and
//! `memclass_pair`, next to the one-byte searches for the same first set.
//!
//! The pair is the date fixture's: an ASCII digit followed by `/` or a
//! digit, which both searches accept exactly.
//!
//! - `no_hit`: one call over a haystack with no candidate, so throughput
//!   is the cost of the search itself.
//! - `short`: one call over 1 to 64 bytes with no candidate: the cost per
//!   call on line-sized input, where the 16-byte and short-input paths
//!   run.
//! - `skip`: the way a scan loop calls a search (find the next candidate,
//!   step past it, search again) over 1 MiB of random bytes, large enough
//!   that the branch predictor cannot learn the input.  A pair stops 23
//!   times less often than its first byte there.  `memclass_pair/widened`
//!   is `0a|1b|...|9j`: ten single pairs widened into 8 buckets.
//!
//! Run with: `cargo bench --bench pair_search`

use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

use rethoc_engine::memclass::{MemclassTable, memclass};
use rethoc_engine::memclass_pair::{MemclassPairTable, memclass_pair};
use rethoc_engine::{memrange_pair, memrange_simd};

fn set_of(bytes: impl IntoIterator<Item = u8>) -> [bool; 256] {
    let mut set = [false; 256];
    for b in bytes {
        set[usize::from(b)] = true;
    }
    set
}

fn digits() -> MemclassTable {
    MemclassTable::from_set(&set_of(b'0'..=b'9')).unwrap()
}

fn date_pairs() -> MemclassPairTable {
    MemclassPairTable::from_products(&[(set_of(b'0'..=b'9'), set_of(b'/'..=b'9'))])
}

/// Every search of the comparison, as a closure over the haystack.
type Search<'a> = (&'a str, Box<dyn Fn(&[u8]) -> Option<usize> + 'a>);

fn searches<'a>(class: &'a MemclassTable, pairs: &'a MemclassPairTable) -> Vec<Search<'a>> {
    vec![
        ("memrange", Box::new(|h| memrange_simd(b'0', b'9', h))),
        ("memclass", Box::new(move |h| memclass(class, h))),
        (
            "memrange_pair",
            Box::new(|h| memrange_pair(b'0', b'9', b'/', b'9', h)),
        ),
        ("memclass_pair", Box::new(move |h| memclass_pair(pairs, h))),
    ]
}

fn bench_no_hit(c: &mut Criterion) {
    let mut group = c.benchmark_group("pair_search/no_hit");
    let (class, pairs) = (digits(), date_pairs());
    for size in [16 * 1024, 1024 * 1024] {
        let hay = vec![b'x'; size];
        group.throughput(Throughput::Bytes(size as u64));
        for (name, search) in searches(&class, &pairs) {
            group.bench_with_input(BenchmarkId::new(name, size), &hay, |b, hay| {
                b.iter(|| assert_eq!(search(black_box(hay)), None));
            });
        }
    }
    group.finish();
}

fn bench_short(c: &mut Criterion) {
    let mut group = c.benchmark_group("pair_search/short");
    let (class, pairs) = (digits(), date_pairs());
    let hay = [b'x'; 64];
    for len in [1, 2, 3, 4, 8, 15, 16, 17, 24, 32, 33, 48, 64] {
        group.throughput(Throughput::Bytes(len as u64));
        for (name, search) in searches(&class, &pairs) {
            group.bench_with_input(BenchmarkId::new(name, len), &hay[..len], |b, hay| {
                b.iter(|| assert_eq!(search(black_box(hay)), None));
            });
        }
    }
    group.finish();
}

/// Candidates found by calling `find` the way a scan loop does.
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
    let mut group = c.benchmark_group("pair_search/skip");
    let mut state: u32 = 0x9E37_79B9;
    let hay: Vec<u8> = (0..1024 * 1024)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    group.throughput(Throughput::Bytes(hay.len() as u64));
    let (class, pairs) = (digits(), date_pairs());
    for (name, search) in searches(&class, &pairs) {
        group.bench_function(name, |b| b.iter(|| count(black_box(&hay), &search)));
    }
    let widened = MemclassPairTable::from_products(
        &(0..10u8)
            .map(|i| (set_of([b'0' + i]), set_of([b'a' + i])))
            .collect::<Vec<_>>(),
    );
    group.bench_function("memclass_pair/widened", |b| {
        b.iter(|| count(black_box(&hay), |h| memclass_pair(&widened, h)))
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = bench_no_hit, bench_short, bench_skip
}
criterion_main!(benches);
