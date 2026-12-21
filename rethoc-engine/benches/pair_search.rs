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
//! The `literal` groups are the searches for a literal prefilter, on the
//! text of `control_tier1_literal_text` (1 MiB drawn from 70 bytes, same
//! generator and seed), next to the searches they are held to:
//!
//! - `literal/no_hit`: one call over 1 MiB of that text without any first
//!   byte of the literals, so no candidate: the cost of the loop.
//! - `literal/windows`: every hit counted in 1500-byte and 64-byte windows
//!   taken in turn, a search never crossing the end of a window: the cost
//!   of a call on packet- and line-sized input.
//! - `literal/skip`: every hit counted over the whole text: the loop plus
//!   the stops.
//! - `literal/dense`: `fxfx...` and random `f`/`x`, the first byte
//!   everywhere and the pair `fo` nowhere.
//! - `literal/worst`: `fofo...`, the pair `fo` at every other position,
//!   and `oooo...` with the pair `oo`, at every position.  Reported, not
//!   gated: the floor a choice of positions has to stay away from.
//!
//! A pair search is named by the positions of `foobar` it tests: `0,1` is
//! `f` then `o`, `0,3` is `f` then `b` three bytes later (the pair
//! `memchr` picks for `foobar` by its frequency table), `1,2` is `o`, `o`.
//! `memchr`'s packed pair cannot search fewer bytes than its
//! `min_haystack_len()`; the rest of a window that short is searched with
//! `memchr::memmem` instead, as the probe of the plan did.  The packed
//! pair does not report a first byte among the last positions, whose
//! second byte is not in the haystack; `packed_pair_*_tail` adds that check
//! a streaming caller needs, which gives it the contract of
//! `memmask_pair`, and its hits on this text (where the rest of a window is
//! shorter than `min_haystack_len()`, `memmem` finds whole needles only,
//! fewer stops than a pair search).  A name ending in `_i` tests both bytes without regard
//! to case.  `keywords_i`
//! is `select`, `union`, `insert` without regard to case: `memclass` on
//! the six first bytes (today's prefilter), `memclass_pair` on the
//! twelve pairs of their first two bytes, and `memclass_pair_at` on the
//! twelve pairs of their first and third bytes (`_02`).
//!
//! Run with: `cargo bench --bench pair_search`

use std::hint::black_box;
use std::ops::Deref;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use memchr::memmem;

use rethoc_engine::memclass::{MemclassTable, memclass};
use rethoc_engine::memclass_pair::{MemclassPairTable, memclass_pair, memclass_pair_at};
use rethoc_engine::memmask_pair::{MaskedByte, MaskedPair, memmask_pair};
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

// ---------------------------------------------------------------------------
// Literal prefilters
// ---------------------------------------------------------------------------

/// The alphabet of `control_tier1_literal_text`
/// (`benches/common/reengage_cases.rs`).
const TEXT: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 /=&?.-_";

/// The literal whose positions the pair searches test.
const NEEDLE: &[u8] = b"foobar";

/// The keywords of `keywords_i`.
const KEYWORDS: [&[u8]; 3] = [b"select", b"union", b"insert"];

const MIB: usize = 1024 * 1024;

/// A haystack that starts on a cache line.  Where a large allocation
/// starts within its line depends on what was allocated before; that moved
/// both a pair search and its reference by over 10% between runs.
struct Aligned {
    buf: Vec<u8>,
    start: usize,
}

impl Aligned {
    fn new(bytes: impl ExactSizeIterator<Item = u8>) -> Self {
        let mut buf = vec![0; bytes.len() + 64];
        let start = buf.as_ptr().align_offset(64);
        for (slot, byte) in buf[start..].iter_mut().zip(bytes) {
            *slot = byte;
        }
        buf.truncate(start + buf.len() - 64);
        Self { buf, start }
    }
}

impl Deref for Aligned {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buf[self.start..]
    }
}

/// `len` bytes drawn uniformly from `alphabet`: the `random` of
/// `benches/common/reengage_cases.rs` (xorshift64, same seed).
fn random(alphabet: &[u8], len: usize) -> Aligned {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    Aligned::new((0..len).map(|_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        alphabet[(state >> 33) as usize % alphabet.len()]
    }))
}

/// `pattern` repeated over `len` bytes.
fn repeat(pattern: &[u8], len: usize) -> Aligned {
    Aligned::new((0..len).map(|i| pattern[i % pattern.len()]))
}

/// Both cases of an ASCII letter, the byte itself otherwise.
fn either_case(byte: u8) -> [u8; 2] {
    [byte.to_ascii_lowercase(), byte.to_ascii_uppercase()]
}

/// A search of the `literal` groups and its name.
type LiteralSearch<'a> = (String, Box<dyn Fn(&[u8]) -> Option<usize> + 'a>);

/// The searches for [`NEEDLE`] that do not take a pair: `memchr` on its
/// first byte and `memchr::memmem`.
fn needle_searches() -> Vec<LiteralSearch<'static>> {
    let finder = memmem::Finder::new(NEEDLE).into_owned();
    let first = NEEDLE[0];
    vec![
        (
            format!("memchr_{}", first as char),
            Box::new(move |h| memchr::memchr(first, h)),
        ),
        ("memmem".into(), Box::new(move |h| finder.find(h))),
    ]
}

/// The searches on positions `i` and `j` of [`NEEDLE`].
fn pair_searches(i: usize, j: usize) -> Vec<LiteralSearch<'static>> {
    let (a, b) = (NEEDLE[i], NEEDLE[j]);
    let mut searches: Vec<LiteralSearch<'static>> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        use memchr::arch::all::packedpair::Pair;
        use memchr::arch::x86_64::avx2::packedpair::Finder;
        let pair = Pair::with_indices(NEEDLE, i as u8, j as u8).expect("two positions");
        if let Some(packed) = Finder::with_pair(NEEDLE, pair) {
            let finder = memmem::Finder::new(NEEDLE).into_owned();
            let search = move |h: &[u8]| {
                if h.len() >= packed.min_haystack_len() {
                    packed.find_prefilter(h)
                } else {
                    finder.find(h)
                }
            };
            searches.push((format!("packed_pair_{i}{j}"), Box::new(search.clone())));
            // The last positions a streaming caller cannot rule out, which
            // the packed pair does not report: the contract of the pair
            // searches of this crate.
            let distance = j - i;
            searches.push((
                format!("packed_pair_{i}{j}_tail"),
                Box::new(move |h| {
                    search(h).or_else(|| {
                        let tail = h.len().saturating_sub(distance);
                        h[tail..].iter().position(|&x| x == a).map(|k| tail + k)
                    })
                }),
            ));
        }
    }
    let distance = (j - i) as u8;
    let exact = MaskedPair::new(MaskedByte::exact(a), MaskedByte::exact(b), distance);
    let exact = exact.expect("a distance in range");
    searches.push((
        format!("memmask_pair_{i}{j}"),
        Box::new(move |h| memmask_pair(&exact, h)),
    ));
    let caseless = MaskedPair::new(
        MaskedByte::ascii_caseless(a),
        MaskedByte::ascii_caseless(b),
        distance,
    );
    let caseless = caseless.expect("a distance in range");
    searches.push((
        format!("memmask_pair_{i}{j}_i"),
        Box::new(move |h| memmask_pair(&caseless, h)),
    ));
    let table = MemclassPairTable::from_products(&[(set_of([a]), set_of([b]))]);
    if j == i + 1 {
        searches.push((
            format!("memclass_pair_{i}{j}"),
            Box::new(move |h| memclass_pair(&table, h)),
        ));
    }
    searches.push((
        format!("memclass_pair_at_{i}{j}"),
        Box::new(move |h| memclass_pair_at(&table, distance, h)),
    ));
    searches
}

/// Today's search and the pair search for [`KEYWORDS`] without regard to
/// case.
fn keyword_searches() -> Vec<LiteralSearch<'static>> {
    let firsts = MemclassTable::from_set(&set_of(KEYWORDS.iter().flat_map(|k| either_case(k[0]))))
        .expect("six bytes");
    let pairs = MemclassPairTable::from_products(
        &KEYWORDS
            .iter()
            .map(|k| (set_of(either_case(k[0])), set_of(either_case(k[1]))))
            .collect::<Vec<_>>(),
    );
    let pairs_02 = MemclassPairTable::from_products(
        &KEYWORDS
            .iter()
            .map(|k| (set_of(either_case(k[0])), set_of(either_case(k[2]))))
            .collect::<Vec<_>>(),
    );
    vec![
        (
            "memclass_pair_at_keywords_i_02".into(),
            Box::new(move |h| memclass_pair_at(&pairs_02, 2, h)),
        ),
        (
            "memclass_keywords_i".into(),
            Box::new(move |h| memclass(&firsts, h)),
        ),
        (
            "memclass_pair_keywords_i".into(),
            Box::new(move |h| memclass_pair(&pairs, h)),
        ),
    ]
}

/// Every search of `no_hit`, `windows` and `skip`.
fn literal_searches() -> Vec<LiteralSearch<'static>> {
    let mut searches = needle_searches();
    searches.extend(pair_searches(0, 1));
    searches.extend(pair_searches(0, 3));
    searches.extend(keyword_searches());
    searches
}

/// Hits found by calling `find` the way a scan loop does, in each
/// `window` bytes of `hay` in turn.
fn count_in_windows(hay: &[u8], window: usize, find: impl Fn(&[u8]) -> Option<usize>) -> usize {
    hay.chunks(window).map(|w| count(w, &find)).sum()
}

fn bench_literal_no_hit(c: &mut Criterion) {
    let mut group = c.benchmark_group("pair_search/literal/no_hit");
    let firsts: Vec<u8> = KEYWORDS
        .iter()
        .map(|k| k[0])
        .chain([NEEDLE[0]])
        .flat_map(either_case)
        .collect();
    let alphabet: Vec<u8> = TEXT
        .iter()
        .copied()
        .filter(|b| !firsts.contains(b))
        .collect();
    let hay = random(&alphabet, MIB);
    group.throughput(Throughput::Bytes(hay.len() as u64));
    for (name, search) in literal_searches() {
        group.bench_function(name, |b| {
            b.iter(|| assert_eq!(search(black_box(&hay)), None))
        });
    }
    group.finish();
}

fn bench_literal_windows(c: &mut Criterion) {
    let mut group = c.benchmark_group("pair_search/literal/windows");
    let hay = random(TEXT, MIB);
    group.throughput(Throughput::Bytes(hay.len() as u64));
    for window in [1500, 64] {
        for (name, search) in literal_searches() {
            group.bench_function(BenchmarkId::new(name, window), |b| {
                b.iter(|| count_in_windows(black_box(&hay), window, &search))
            });
        }
    }
    group.finish();
}

fn bench_literal_skip(c: &mut Criterion) {
    let mut group = c.benchmark_group("pair_search/literal/skip");
    let hay = random(TEXT, MIB);
    group.throughput(Throughput::Bytes(hay.len() as u64));
    for (name, search) in literal_searches() {
        group.bench_function(name, |b| b.iter(|| count(black_box(&hay), &search)));
    }
    group.finish();
}

/// Each haystack with the positions of [`NEEDLE`] searched in it, and the
/// searches that take no pair when the first position is the first byte.
fn bench_literal_haystacks(
    c: &mut Criterion,
    group: &str,
    cases: &[(&str, Aligned, usize, usize)],
) {
    let mut group = c.benchmark_group(group);
    for (input, hay, i, j) in cases {
        group.throughput(Throughput::Bytes(hay.len() as u64));
        let mut searches = if *i == 0 {
            needle_searches()
        } else {
            Vec::new()
        };
        searches.extend(pair_searches(*i, *j));
        for (name, search) in searches {
            group.bench_function(BenchmarkId::new(name, input), |b| {
                b.iter(|| count(black_box(hay), &search))
            });
        }
    }
    group.finish();
}

fn bench_literal_dense(c: &mut Criterion) {
    let cases = [
        ("fx", repeat(b"fx", MIB), 0, 1),
        ("random_fx", random(b"fx", MIB), 0, 1),
    ];
    bench_literal_haystacks(c, "pair_search/literal/dense", &cases);
}

fn bench_literal_worst(c: &mut Criterion) {
    let cases = [
        ("fo", repeat(b"fo", MIB), 0, 1),
        ("o", repeat(b"o", MIB), 1, 2),
    ];
    bench_literal_haystacks(c, "pair_search/literal/worst", &cases);
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = bench_no_hit, bench_short, bench_skip, bench_literal_no_hit,
        bench_literal_windows, bench_literal_skip, bench_literal_dense, bench_literal_worst
}
criterion_main!(benches);
