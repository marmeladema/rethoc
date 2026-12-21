//! SIMD-accelerated search for a pair of adjacent bytes from a class of
//! byte pairs.
//!
//! `memclass_pair(table, haystack)` finds the first index `i` such that
//! `(haystack[i], haystack[i + 1])` is in the class, or such that `i` is
//! the last index and `haystack[i]` can begin a pair of the class: its
//! successor is not in the haystack (it may be in the next chunk of a
//! stream), so it cannot be ruled out.
//!
//! **Core technique** (Hyperscan's "double shufti"): the class table of
//! [`crate::memclass`] twice, once for the first byte and once for the
//! second.  Each of the 8 bits stands for a *bucket*: a set of high
//! nibbles times a set of low nibbles for the first byte, times the same
//! for the second byte.  A pair is a member iff some bit is set in all
//! four lookups: two shuffles per byte and two loads (at `i` and `i + 1`)
//! per vector.
//!
//! A class is built from products of byte sets (`A × B`: any byte of `A`
//! followed by any byte of `B`).  One that needs more than 8 buckets is
//! widened: buckets are merged into their bounding boxes, the merge that
//! adds the fewest pairs first.  The table then accepts a superset of the
//! class, which costs a search more stops, never a missed pair.
//!
//! `memclass_pair_at(table, distance, haystack)` reads the second byte
//! `distance` bytes after the first (1 to [`MAX_PAIR_DISTANCE`]) with the
//! same table, and reports a first byte among the last `distance` positions
//! as `memclass_pair` does the last one.  At distance 1 it is
//! `memclass_pair`.
//!
//! Provides SSSE3/AVX2 paths on x86_64 and a scalar fallback elsewhere
//! (on aarch64 too, for now).

use std::collections::BTreeMap;

use crate::memclass::rectangles;
pub use crate::memmask_pair::MAX_PAIR_DISTANCE;

/// Precomputed lookup tables for SIMD byte-pair class membership testing.
///
/// A pair `(a, b)` is a member iff
/// `lo1[a & 0xF] & hi1[a >> 4] & lo2[b & 0xF] & hi2[b >> 4] != 0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemclassPairTable {
    /// First byte, indexed by its low nibble.
    pub(crate) lo1: [u8; 16],
    /// First byte, indexed by its high nibble.
    pub(crate) hi1: [u8; 16],
    /// Second byte, indexed by its low nibble.
    pub(crate) lo2: [u8; 16],
    /// Second byte, indexed by its high nibble.
    pub(crate) hi2: [u8; 16],
}

/// A bucket: high and low nibble sets of the first byte, then of the
/// second byte, as 16-bit masks.
type Bucket = [u16; 4];

/// Buckets kept before the greedy merge, whose cost is quadratic in their
/// number at each step.  Beyond it, neighbours in sorted order are merged
/// first.  Construction stays bounded for any number of products.
const MAX_GREEDY_BUCKETS: usize = 64;

impl MemclassPairTable {
    /// Lookup tables that accept every pair `(a, b)` with `first[a]` and
    /// `second[b]` for one of `products`, and as few other pairs as the 8
    /// buckets allow.  The result is exact when the class fits in 8
    /// buckets (see the module docs), a superset otherwise.  No products,
    /// or only empty ones, give a table that accepts nothing.
    pub fn from_products(products: &[([bool; 256], [bool; 256])]) -> Self {
        let products: Vec<([bool; 256], [bool; 256])> = products
            .iter()
            .filter(|(a, b)| a.contains(&true) && b.contains(&true))
            .copied()
            .collect();
        let buckets = widen(exact_buckets(normalize(products)), 8);
        let mut table = Self {
            lo1: [0; 16],
            hi1: [0; 16],
            lo2: [0; 16],
            hi2: [0; 16],
        };
        for (bit, bucket) in buckets.iter().enumerate() {
            for nibble in 0..16 {
                let mark = |mask: u16| u8::from(mask >> nibble & 1 != 0) << bit;
                table.hi1[nibble] |= mark(bucket[0]);
                table.lo1[nibble] |= mark(bucket[1]);
                table.hi2[nibble] |= mark(bucket[2]);
                table.lo2[nibble] |= mark(bucket[3]);
            }
        }
        table
    }

    /// The buckets whose first byte `a` can be.
    #[inline]
    fn first(&self, a: u8) -> u8 {
        self.lo1[usize::from(a & 0x0F)] & self.hi1[usize::from(a >> 4)]
    }

    /// The buckets whose second byte `b` can be.
    #[inline]
    fn second(&self, b: u8) -> u8 {
        self.lo2[usize::from(b & 0x0F)] & self.hi2[usize::from(b >> 4)]
    }

    /// Scalar membership test for a pair.
    #[inline]
    pub fn contains(&self, a: u8, b: u8) -> bool {
        self.first(a) & self.second(b) != 0
    }

    /// Whether `a` begins some pair of the class.
    #[inline]
    pub fn contains_first(&self, a: u8) -> bool {
        self.first(a) != 0
    }

    /// Whether the table takes no pair but those of `products`, the ones
    /// it was built from: false when [`from_products`](Self::from_products)
    /// widened the class to fit its buckets.
    pub fn is_exact(&self, products: &[([bool; 256], [bool; 256])]) -> bool {
        // The first bytes of the pairs of the products, by second byte.
        let mut firsts = [[0u64; 4]; 256];
        for (first, second) in products {
            let mut bits = [0u64; 4];
            for a in (0..256).filter(|&a| first[a]) {
                bits[a / 64] |= 1 << (a % 64);
            }
            for b in (0..256).filter(|&b| second[b]) {
                for (w, bits) in firsts[b].iter_mut().zip(bits) {
                    *w |= bits;
                }
            }
        }
        // Those of the table depend on the buckets of the second byte only.
        let mut taken: [Option<[u64; 4]>; 256] = [None; 256];
        (0..=255u8).all(|b| {
            let buckets = self.second(b);
            let taken = taken[usize::from(buckets)].get_or_insert_with(|| {
                let mut bits = [0u64; 4];
                for a in (0..=255u8).filter(|&a| self.first(a) & buckets != 0) {
                    bits[usize::from(a / 64)] |= 1 << (a % 64);
                }
                bits
            });
            taken
                .iter()
                .zip(firsts[usize::from(b)])
                .all(|(taken, wanted)| taken & !wanted == 0)
        })
    }
}

fn union(a: [bool; 256], b: [bool; 256]) -> [bool; 256] {
    std::array::from_fn(|i| a[i] | b[i])
}

/// Merge products with the same second set (taking the union of their
/// first sets), then those with the same first set, until neither
/// changes anything.  Exact.
fn normalize(mut products: Vec<([bool; 256], [bool; 256])>) -> Vec<([bool; 256], [bool; 256])> {
    loop {
        let before = products.len();
        let mut by_second: BTreeMap<[bool; 256], [bool; 256]> = BTreeMap::new();
        for (a, b) in products {
            let first = by_second.entry(b).or_insert([false; 256]);
            *first = union(*first, a);
        }
        let mut by_first: BTreeMap<[bool; 256], [bool; 256]> = BTreeMap::new();
        for (b, a) in by_second {
            let second = by_first.entry(a).or_insert([false; 256]);
            *second = union(*second, b);
        }
        products = by_first.into_iter().collect();
        if products.len() == before {
            return products;
        }
    }
}

/// Buckets that cover the products exactly, as few as merging buckets
/// that differ in one nibble set only gives (their union is a bucket).
fn exact_buckets(products: Vec<([bool; 256], [bool; 256])>) -> Vec<Bucket> {
    let mut buckets: Vec<Bucket> = Vec::new();
    for (a, b) in products {
        let second = rectangles(&b);
        for (h1, l1) in rectangles(&a) {
            buckets.extend(second.iter().map(|&(h2, l2)| [h1, l1, h2, l2]));
        }
    }
    loop {
        let before = buckets.len();
        for dim in 0..4 {
            // The other three nibble sets, in order, as the key.
            let other = |k: usize| if k < dim { k } else { k + 1 };
            let mut merged: BTreeMap<[u16; 3], u16> = BTreeMap::new();
            for bucket in &buckets {
                let key = std::array::from_fn(|k| bucket[other(k)]);
                *merged.entry(key).or_default() |= bucket[dim];
            }
            buckets = merged
                .into_iter()
                .map(|(key, mask)| {
                    let mut bucket = [mask; 4];
                    for (k, &m) in key.iter().enumerate() {
                        bucket[other(k)] = m;
                    }
                    bucket
                })
                .collect();
        }
        if buckets.len() == before {
            return buckets;
        }
    }
}

/// Number of byte pairs in a bucket.
fn volume(b: &Bucket) -> u64 {
    b.iter().map(|m| u64::from(m.count_ones())).product()
}

/// The smallest bucket that contains both.
fn hull(a: &Bucket, b: &Bucket) -> Bucket {
    std::array::from_fn(|d| a[d] | b[d])
}

/// Pairs that merging `a` and `b` into their hull adds.
fn merge_cost(a: &Bucket, b: &Bucket) -> u64 {
    let overlap: u64 = (0..4)
        .map(|d| u64::from((a[d] & b[d]).count_ones()))
        .product();
    volume(&hull(a, b)) + overlap - volume(a) - volume(b)
}

/// Merge buckets into their hulls until at most `max` remain: neighbours
/// in sorted order while there are more than [`MAX_GREEDY_BUCKETS`], then
/// the pair whose hull adds the fewest pairs.  A bucket inside another is
/// dropped.
fn widen(mut buckets: Vec<Bucket>, max: usize) -> Vec<Bucket> {
    buckets.sort_unstable();
    while buckets.len() > MAX_GREEDY_BUCKETS.max(max) {
        buckets = buckets
            .chunks(2)
            .map(|c| c.iter().fold([0; 4], |h, b| hull(&h, b)))
            .collect();
    }
    while buckets.len() > max {
        let mut best = (u64::MAX, 0, 0);
        for i in 0..buckets.len() {
            for j in i + 1..buckets.len() {
                let cost = merge_cost(&buckets[i], &buckets[j]);
                if cost < best.0 {
                    best = (cost, i, j);
                }
            }
        }
        let (_, i, j) = best;
        let merged = hull(&buckets[i], &buckets[j]);
        buckets.swap_remove(j);
        buckets[i] = merged;
        buckets.retain(|b| *b == merged || hull(b, &merged) != merged);
    }
    buckets
}

/// Find the first index `i` such that `(haystack[i], haystack[i + 1])`
/// belongs to the class defined by `table`, or such that `i` is the last
/// index and `haystack[i]` begins a pair of the class.
///
/// Returns `None` if the haystack is empty or there is no such index.
///
/// Uses SIMD acceleration (SSSE3/AVX2 on x86_64) when available, falling
/// back to a scalar loop on other targets.
#[inline]
pub fn memclass_pair(table: &MemclassPairTable, haystack: &[u8]) -> Option<usize> {
    imp::memclass_pair(table, haystack)
}

/// [`memclass_pair`] a byte at a time: the reference for tests and
/// benches.
#[doc(hidden)]
pub fn memclass_pair_scalar(table: &MemclassPairTable, haystack: &[u8]) -> Option<usize> {
    let (&last, body) = haystack.split_last()?;
    body.iter()
        .zip(&haystack[1..])
        .position(|(&a, &b)| table.contains(a, b))
        .or_else(|| table.contains_first(last).then_some(body.len()))
}

/// Find the first index `i` such that `haystack[i]` begins a pair of the
/// class defined by `table` and either `haystack[i + distance]` completes
/// it, or `i + distance` is not in the haystack.
///
/// Returns `None` if the haystack is empty or there is no such index.  At
/// distance 1 this is [`memclass_pair`], which a caller whose distance is
/// always 1 should call: it skips the check of the distance, which costs a
/// search of 64 bytes over 10%.
///
/// # Panics
///
/// If `distance` is not 1 to [`MAX_PAIR_DISTANCE`].
#[inline]
pub fn memclass_pair_at(table: &MemclassPairTable, distance: u8, haystack: &[u8]) -> Option<usize> {
    assert!(
        (1..=MAX_PAIR_DISTANCE).contains(&distance),
        "pair distance {distance}"
    );
    if distance == 1 {
        return memclass_pair(table, haystack);
    }
    imp::memclass_pair_at(table, usize::from(distance), haystack)
}

/// [`memclass_pair_at`] a byte at a time.
#[doc(hidden)]
pub fn memclass_pair_at_scalar(
    table: &MemclassPairTable,
    distance: u8,
    haystack: &[u8],
) -> Option<usize> {
    let distance = usize::from(distance);
    haystack.iter().enumerate().position(|(i, &a)| {
        table.contains_first(a)
            && haystack
                .get(i + distance)
                .is_none_or(|&b| table.contains(a, b))
    })
}

// ---------------------------------------------------------------------------
// x86_64: SSSE3 (16 B) + AVX2 (32 B)
// ---------------------------------------------------------------------------
#[cfg(target_arch = "x86_64")]
mod imp {
    use super::{MemclassPairTable, memclass_pair_at_scalar, memclass_pair_scalar};
    use crate::simd_load::{PARTIAL_MIN, SHL_MAX, load_partial};
    use core::arch::x86_64::*;

    const SSE_WIDTH: usize = 16;
    const AVX2_WIDTH: usize = 32;

    /// 0xFF at index 15 only: the 16 bytes from `16 - n` have it in lane
    /// `n - 1`.
    static LAST_LANE: [u8; 32] = {
        let mut lanes = [0; 32];
        lanes[15] = 0xFF;
        lanes
    };

    #[inline]
    pub(super) fn memclass_pair(table: &MemclassPairTable, haystack: &[u8]) -> Option<usize> {
        let len = haystack.len();
        if len < PARTIAL_MIN {
            // A byte loop beats assembling a vector, as for `memclass`.
            return memclass_pair_scalar(table, haystack);
        }
        if len > AVX2_WIDTH && is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 detected at runtime.
            unsafe { memclass_pair_avx2(table, haystack) }
        } else if is_x86_feature_detected!("ssse3") {
            // SAFETY: SSSE3 detected at runtime.
            unsafe { memclass_pair_ssse3(table, haystack) }
        } else {
            memclass_pair_scalar(table, haystack)
        }
    }

    /// The bucket bits of each byte of `chunk` in one byte's tables.
    #[inline(always)]
    unsafe fn lookup_sse(chunk: __m128i, lo: __m128i, hi: __m128i) -> __m128i {
        // SAFETY: the caller has SSSE3; register-only intrinsics.
        unsafe {
            let nibble = _mm_set1_epi8(0x0F);
            _mm_and_si128(
                _mm_shuffle_epi8(lo, _mm_and_si128(chunk, nibble)),
                _mm_shuffle_epi8(hi, _mm_and_si128(_mm_srli_epi16::<4>(chunk), nibble)),
            )
        }
    }

    /// Bit `i` set iff lane `i` of `buckets` is not zero.
    #[inline(always)]
    unsafe fn hits_sse(buckets: __m128i) -> u32 {
        // SAFETY: the caller has SSE2; register-only intrinsics.
        unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(buckets, _mm_setzero_si128())) as u32 ^ 0xFFFF }
    }

    /// 16 positions per vector, two loads; up to 16 bytes, one vector
    /// assembled by [`load_partial`].
    #[target_feature(enable = "ssse3")]
    pub(super) unsafe fn memclass_pair_ssse3(
        table: &MemclassPairTable,
        haystack: &[u8],
    ) -> Option<usize> {
        let len = haystack.len();
        if len == 0 {
            return None;
        }
        // SAFETY: SSSE3 is enabled on this function; the tables are 16
        // bytes.  Loads at `p` and `p + 1` read `p .. p + 17`, within
        // `haystack` while `p < len - 16`; the final load reads
        // `len - 16 .. len`.
        unsafe {
            let load = |t: &[u8; 16]| _mm_loadu_si128(t.as_ptr().cast());
            let tables = [
                load(&table.lo1),
                load(&table.hi1),
                load(&table.lo2),
                load(&table.hi2),
            ];
            if len <= SSE_WIDTH {
                return window_sse(load_partial(haystack), len, &tables);
            }
            let ptr = haystack.as_ptr();
            let mut p = 0;
            while p < len - SSE_WIDTH {
                debug_assert!(p + SSE_WIDTH < len);
                let first = lookup_sse(_mm_loadu_si128(ptr.add(p).cast()), tables[0], tables[1]);
                let second =
                    lookup_sse(_mm_loadu_si128(ptr.add(p + 1).cast()), tables[2], tables[3]);
                let bits = hits_sse(_mm_and_si128(first, second));
                if bits != 0 {
                    return Some(p + bits.trailing_zeros() as usize);
                }
                p += SSE_WIDTH;
            }
            let last = len - SSE_WIDTH;
            window_sse(_mm_loadu_si128(ptr.add(last).cast()), SSE_WIDTH, &tables).map(|i| last + i)
        }
    }

    /// The last `n` bytes of a haystack (1 to 16) in the low lanes of
    /// `chunk`: the first position whose pair is in the class, or the
    /// last one if its byte begins a pair (its successor is not in the
    /// haystack: all its second-byte bits are set).  One load: the second
    /// bytes are `chunk` shifted down a lane.
    #[inline(always)]
    unsafe fn window_sse(chunk: __m128i, n: usize, tables: &[__m128i; 4]) -> Option<usize> {
        debug_assert!((1..=SSE_WIDTH).contains(&n));
        // SAFETY: the caller has SSSE3; `LAST_LANE[16 - n..]` holds at
        // least 16 bytes.
        let bits = unsafe {
            let first = lookup_sse(chunk, tables[0], tables[1]);
            let second = _mm_or_si128(
                lookup_sse(_mm_srli_si128::<1>(chunk), tables[2], tables[3]),
                _mm_loadu_si128(LAST_LANE[SSE_WIDTH - n..].as_ptr().cast()),
            );
            hits_sse(_mm_and_si128(first, second))
        };
        let bits = bits & (u32::MAX >> (32 - n));
        (bits != 0).then(|| bits.trailing_zeros() as usize)
    }

    /// 32 positions per vector, two loads; for more than 32 bytes.  The
    /// final vector overlaps the one before it, and the last byte, whose
    /// successor is not in the haystack, is tested on its own.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn memclass_pair_avx2(
        table: &MemclassPairTable,
        haystack: &[u8],
    ) -> Option<usize> {
        let len = haystack.len();
        debug_assert!(len > AVX2_WIDTH);
        // SAFETY: AVX2 is enabled on this function; the tables are 16
        // bytes.  Loads at `p` and `p + 1` read `p .. p + 33`, within
        // `haystack` while `p <= len - 33`, which holds in the loop and
        // for the final pair.
        unsafe {
            let load =
                |t: &[u8; 16]| _mm256_broadcastsi128_si256(_mm_loadu_si128(t.as_ptr().cast()));
            let (lo1, hi1) = (load(&table.lo1), load(&table.hi1));
            let (lo2, hi2) = (load(&table.lo2), load(&table.hi2));
            let nibble = _mm256_set1_epi8(0x0F);
            let lookup = |chunk: __m256i, lo: __m256i, hi: __m256i| {
                _mm256_and_si256(
                    _mm256_shuffle_epi8(lo, _mm256_and_si256(chunk, nibble)),
                    _mm256_shuffle_epi8(
                        hi,
                        _mm256_and_si256(_mm256_srli_epi16::<4>(chunk), nibble),
                    ),
                )
            };
            let ptr = haystack.as_ptr();
            let pair_bits = |p: usize| {
                debug_assert!(p + AVX2_WIDTH < len);
                let first = lookup(_mm256_loadu_si256(ptr.add(p).cast()), lo1, hi1);
                let second = lookup(_mm256_loadu_si256(ptr.add(p + 1).cast()), lo2, hi2);
                let none =
                    _mm256_cmpeq_epi8(_mm256_and_si256(first, second), _mm256_setzero_si256());
                !(_mm256_movemask_epi8(none) as u32)
            };
            let mut p = 0;
            while p < len - AVX2_WIDTH {
                let bits = pair_bits(p);
                if bits != 0 {
                    return Some(p + bits.trailing_zeros() as usize);
                }
                p += AVX2_WIDTH;
            }
            let last = len - AVX2_WIDTH - 1;
            let bits = pair_bits(last);
            if bits != 0 {
                return Some(last + bits.trailing_zeros() as usize);
            }
        }
        table.contains_first(haystack[len - 1]).then_some(len - 1)
    }

    // -- At a distance (2 to 15; distance 1 is `memclass_pair`) --

    /// 0xFF from index 16: the 16 bytes from `16 - k` have it from lane
    /// `k` on.
    static FROM_LANE: [u8; 32] = {
        let mut lanes = [0; 32];
        let mut i = 16;
        while i < 32 {
            lanes[i] = 0xFF;
            i += 1;
        }
        lanes
    };

    #[inline]
    pub(super) fn memclass_pair_at(
        table: &MemclassPairTable,
        distance: usize,
        haystack: &[u8],
    ) -> Option<usize> {
        let len = haystack.len();
        if len < PARTIAL_MIN {
            return memclass_pair_at_scalar(table, distance as u8, haystack);
        }
        if len >= AVX2_WIDTH + distance && is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 detected at runtime; the haystack is long enough.
            unsafe { memclass_pair_at_avx2(table, distance, haystack) }
        } else if is_x86_feature_detected!("ssse3") {
            // SAFETY: SSSE3 detected at runtime.
            unsafe { memclass_pair_at_ssse3(table, distance, haystack) }
        } else {
            memclass_pair_at_scalar(table, distance as u8, haystack)
        }
    }

    /// 16 positions per vector, two loads.  Up to 16 bytes, two vectors
    /// assembled by [`load_partial`].
    #[target_feature(enable = "ssse3")]
    pub(super) unsafe fn memclass_pair_at_ssse3(
        table: &MemclassPairTable,
        distance: usize,
        haystack: &[u8],
    ) -> Option<usize> {
        let len = haystack.len();
        debug_assert!((1..16).contains(&distance));
        // SAFETY: SSSE3 is enabled on this function; the tables are 16
        // bytes, `FROM_LANE[16 - k..]` holds 16 for `k <= 16`.  The loop
        // loads `p .. p + 16` and `p + distance .. p + distance + 16`
        // while `p + 16 + distance <= len`; the final loads read
        // `len - 16 - distance .. len` when that is not negative, else
        // `0 .. 16` (`len > 16`), and `len - 16 .. len`.
        unsafe {
            let load = |t: &[u8; 16]| _mm_loadu_si128(t.as_ptr().cast());
            let (lo1, hi1) = (load(&table.lo1), load(&table.hi1));
            let (lo2, hi2) = (load(&table.lo2), load(&table.hi2));
            // The positions among the low `n` lanes whose first byte, in
            // `a`, begins a pair that the second byte, in `b`, completes,
            // or whose second byte is past the end of the haystack (lane
            // `seconds` on).
            let window = |a: __m128i, b: __m128i, seconds: usize, n: usize| {
                let past_end = _mm_loadu_si128(FROM_LANE[SSE_WIDTH - seconds..].as_ptr().cast());
                let second = _mm_or_si128(lookup_sse(b, lo2, hi2), past_end);
                let bits = hits_sse(_mm_and_si128(lookup_sse(a, lo1, hi1), second));
                let bits = bits & !SHL_MAX[n];
                (bits != 0).then(|| bits.trailing_zeros() as usize)
            };
            if len <= SSE_WIDTH {
                if len == 0 {
                    return None;
                }
                let rest = haystack.get(distance..).unwrap_or_default();
                return window(
                    load_partial(haystack),
                    load_partial(rest),
                    len.saturating_sub(distance),
                    len,
                );
            }
            let ptr = haystack.as_ptr();
            let chunk = |p: usize| _mm_loadu_si128(ptr.add(p).cast());
            let pair_bits = |p: usize| {
                let first = lookup_sse(chunk(p), lo1, hi1);
                hits_sse(_mm_and_si128(
                    first,
                    lookup_sse(chunk(p + distance), lo2, hi2),
                ))
            };
            if let Some(end) = len.checked_sub(SSE_WIDTH + distance) {
                let mut p = 0;
                while p <= end {
                    let bits = pair_bits(p);
                    if bits != 0 {
                        return Some(p + bits.trailing_zeros() as usize);
                    }
                    p += SSE_WIDTH;
                }
                // The positions up to `len - distance` the loop left: a
                // vector that overlaps the last one.
                let bits = pair_bits(end);
                if bits != 0 {
                    return Some(end + bits.trailing_zeros() as usize);
                }
            } else if let Some(hit) = window(
                chunk(0),
                load_partial(&haystack[distance..]),
                len - distance,
                SSE_WIDTH,
            ) {
                // Fewer than 16 positions have a second byte: the first
                // vector, the others' second bytes taken as completing.
                return Some(hit);
            }
            // The last `distance` positions, the first byte alone.
            let last = len - SSE_WIDTH;
            let bits = hits_sse(lookup_sse(chunk(last), lo1, hi1)) & SHL_MAX[SSE_WIDTH - distance];
            (bits != 0).then(|| last + bits.trailing_zeros() as usize)
        }
    }

    /// 32 positions per vector, two loads; for at least `32 + distance`
    /// bytes.  The final vector overlaps the one before it, and the last
    /// `distance` positions are tested on their first byte alone.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn memclass_pair_at_avx2(
        table: &MemclassPairTable,
        distance: usize,
        haystack: &[u8],
    ) -> Option<usize> {
        let len = haystack.len();
        debug_assert!((1..16).contains(&distance) && len >= AVX2_WIDTH + distance);
        let end = len - AVX2_WIDTH - distance;
        // SAFETY: AVX2 is enabled on this function; the tables are 16
        // bytes.  Loads at `p` and `p + distance` read
        // `p .. p + distance + 32`, within `haystack` while `p <= end`,
        // which holds in the loop and for the final pair; the last load
        // reads `len - 32 .. len`.
        unsafe {
            let load =
                |t: &[u8; 16]| _mm256_broadcastsi128_si256(_mm_loadu_si128(t.as_ptr().cast()));
            let (lo1, hi1) = (load(&table.lo1), load(&table.hi1));
            let (lo2, hi2) = (load(&table.lo2), load(&table.hi2));
            let nibble = _mm256_set1_epi8(0x0F);
            let ptr = haystack.as_ptr();
            let lookup = |p: usize, lo: __m256i, hi: __m256i| {
                let chunk = _mm256_loadu_si256(ptr.add(p).cast());
                _mm256_and_si256(
                    _mm256_shuffle_epi8(lo, _mm256_and_si256(chunk, nibble)),
                    _mm256_shuffle_epi8(
                        hi,
                        _mm256_and_si256(_mm256_srli_epi16::<4>(chunk), nibble),
                    ),
                )
            };
            // Bit `i` set iff lane `i` has a bucket bit.
            let bits = |buckets: __m256i| {
                let none = _mm256_cmpeq_epi8(buckets, _mm256_setzero_si256());
                !(_mm256_movemask_epi8(none) as u32)
            };
            let pair_bits = |p: usize| {
                bits(_mm256_and_si256(
                    lookup(p, lo1, hi1),
                    lookup(p + distance, lo2, hi2),
                ))
            };
            let mut p = 0;
            while p <= end {
                let hits = pair_bits(p);
                if hits != 0 {
                    return Some(p + hits.trailing_zeros() as usize);
                }
                p += AVX2_WIDTH;
            }
            let hits = pair_bits(end);
            if hits != 0 {
                return Some(end + hits.trailing_zeros() as usize);
            }
            let last = len - AVX2_WIDTH;
            let hits = bits(lookup(last, lo1, hi1)) & SHL_MAX[AVX2_WIDTH - distance];
            (hits != 0).then(|| last + hits.trailing_zeros() as usize)
        }
    }
}

// ---------------------------------------------------------------------------
// Other targets (aarch64 included, for now): scalar
// ---------------------------------------------------------------------------
#[cfg(not(target_arch = "x86_64"))]
mod imp {
    use super::{MemclassPairTable, memclass_pair_at_scalar, memclass_pair_scalar};

    #[inline]
    pub(super) fn memclass_pair(table: &MemclassPairTable, haystack: &[u8]) -> Option<usize> {
        memclass_pair_scalar(table, haystack)
    }

    #[inline]
    pub(super) fn memclass_pair_at(
        table: &MemclassPairTable,
        distance: usize,
        haystack: &[u8],
    ) -> Option<usize> {
        memclass_pair_at_scalar(table, distance as u8, haystack)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn set_of(bytes: impl IntoIterator<Item = u8>) -> [bool; 256] {
        let mut set = [false; 256];
        for b in bytes {
            set[usize::from(b)] = true;
        }
        set
    }

    fn in_products(products: &[([bool; 256], [bool; 256])], a: u8, b: u8) -> bool {
        products
            .iter()
            .any(|(first, second)| first[usize::from(a)] && second[usize::from(b)])
    }

    /// Pairs the table accepts, and whether that is exactly the products'.
    fn accepted(table: &MemclassPairTable, products: &[([bool; 256], [bool; 256])]) -> (u32, bool) {
        let mut count = 0;
        let mut exact = true;
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                let (got, want) = (table.contains(a, b), in_products(products, a, b));
                assert!(got || !want, "missed pair ({a:#04x}, {b:#04x})");
                count += u32::from(got);
                exact &= got == want;
            }
            let begins = products
                .iter()
                .any(|(f, s)| f[usize::from(a)] && s.contains(&true));
            assert!(
                table.contains_first(a) || !begins,
                "missed first byte {a:#04x}"
            );
        }
        assert_eq!(table.is_exact(products), exact, "is_exact");
        (count, exact)
    }

    fn lcg(seed: u32) -> impl FnMut() -> u32 {
        let mut state = seed;
        move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 8
        }
    }

    #[test]
    fn table_digit_then_slash_or_digit_is_exact() {
        let products = [(set_of(b'0'..=b'9'), set_of(b'/'..=b'9'))];
        let table = MemclassPairTable::from_products(&products);
        assert_eq!(accepted(&table, &products), (110, true));
        assert!(table.contains_first(b'5') && !table.contains_first(b'/'));
    }

    #[test]
    fn table_empty_and_full() {
        let none = MemclassPairTable::from_products(&[]);
        assert_eq!(accepted(&none, &[]).0, 0);
        let empty = [(set_of(b'a'..=b'z'), [false; 256])];
        assert_eq!(
            accepted(&MemclassPairTable::from_products(&empty), &empty).0,
            0
        );
        let all = [([true; 256], [true; 256])];
        assert_eq!(
            accepted(&MemclassPairTable::from_products(&all), &all),
            (65536, true)
        );
    }

    #[test]
    fn table_products_sharing_a_set_merge_exactly() {
        // Same second set: one product.  Then case pairs: one bucket each.
        let products = [
            (set_of(*b"Gg"), set_of(*b"Ee")),
            (set_of(*b"Pp"), set_of(*b"Oo")),
            (set_of(*b"Hh"), set_of(*b"Ee")),
            (set_of(*b"\t "), set_of(b'a'..=b'z')),
        ];
        let table = MemclassPairTable::from_products(&products);
        assert!(accepted(&table, &products).1);
    }

    #[test]
    fn table_nibble_collisions_stay_out() {
        let products = [
            (set_of([0x12]), set_of([0x34])),
            (set_of([0x56]), set_of([0x78])),
        ];
        let table = MemclassPairTable::from_products(&products);
        assert!(accepted(&table, &products).1);
        for (a, b) in [(0x12, 0x78), (0x56, 0x34), (0x16, 0x34), (0x52, 0x38)] {
            assert!(!table.contains(a, b), "({a:#04x}, {b:#04x})");
        }
    }

    #[test]
    fn table_widens_correlated_pairs() {
        // 0a|1b|...|9j: ten single pairs, two more than there are bits.
        let products: Vec<_> = (0..10u8)
            .map(|i| (set_of([b'0' + i]), set_of([b'a' + i])))
            .collect();
        let table = MemclassPairTable::from_products(&products);
        let (count, exact) = accepted(&table, &products);
        assert!(!exact);
        assert!(count <= 14, "{count} pairs for 10");
    }

    #[test]
    fn table_random_products() {
        let mut next = lcg(0x1234_5678);
        for round in 0..200 {
            let products: Vec<_> = (0..1 + round % 12)
                .map(|_| {
                    let first = set_of((0..1 + next() % 4).map(|_| next() as u8));
                    let second = set_of((0..1 + next() % 6).map(|_| next() as u8));
                    (first, second)
                })
                .collect();
            let table = MemclassPairTable::from_products(&products);
            let (_, exact) = accepted(&table, &products);
            // One product of single bytes always fits.
            if products.len() == 1 && products[0].0.iter().filter(|&&m| m).count() == 1 {
                assert!(exact, "round {round}");
            }
        }
    }

    #[test]
    fn table_many_products_stay_bounded() {
        // A thousand distinct two-byte literals, as in a long alternation.
        let mut next = lcg(42);
        let products: Vec<_> = (0..1000)
            .map(|_| (set_of([next() as u8]), set_of([next() as u8])))
            .collect();
        let table = MemclassPairTable::from_products(&products);
        accepted(&table, &products);
    }

    /// The first index the search must return, by the definition.
    fn expected(table: &MemclassPairTable, hay: &[u8]) -> Option<usize> {
        (0..hay.len()).find(|&i| match hay.get(i + 1) {
            Some(&b) => table.contains(hay[i], b),
            None => table.contains_first(hay[i]),
        })
    }

    fn check(table: &MemclassPairTable, hay: &[u8]) {
        let want = expected(table, hay);
        assert_eq!(memclass_pair(table, hay), want, "dispatch {hay:?}");
        assert_eq!(memclass_pair_scalar(table, hay), want, "scalar {hay:?}");
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("ssse3") {
                // SAFETY: SSSE3 detected at runtime.
                let got = unsafe { imp::memclass_pair_ssse3(table, hay) };
                assert_eq!(got, want, "ssse3 {hay:?}");
            }
            if hay.len() > 32 && is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime; the haystack is long enough.
                let got = unsafe { imp::memclass_pair_avx2(table, hay) };
                assert_eq!(got, want, "avx2 {hay:?}");
            }
        }
    }

    fn date_table() -> MemclassPairTable {
        MemclassPairTable::from_products(&[(set_of(b'0'..=b'9'), set_of(b'/'..=b'9'))])
    }

    #[test]
    fn search_empty_haystack() {
        assert_eq!(memclass_pair(&date_table(), &[]), None);
    }

    #[test]
    fn search_last_byte_begins_a_pair() {
        let table = date_table();
        assert_eq!(memclass_pair(&table, b"7"), Some(0));
        assert_eq!(memclass_pair(&table, b"x7"), Some(1));
        assert_eq!(memclass_pair(&table, b"7x"), None);
        assert_eq!(memclass_pair(&table, b"x7/"), Some(1));
    }

    #[test]
    fn search_pairs_at_vector_boundaries() {
        let table = date_table();
        let mut buf = [b'x'; 128];
        for shift in 0..33 {
            for len in 0..=80 {
                let hay = &mut buf[shift..shift + len];
                check(&table, hay);
                for i in 0..len {
                    // A first byte alone, possibly the last one.
                    hay[i] = b'0';
                    check(&table, hay);
                    if i + 1 < len {
                        hay[i + 1] = b'/';
                        check(&table, hay);
                        hay[i + 1] = b'x';
                    }
                    // A second byte alone.
                    hay[i] = b'/';
                    check(&table, hay);
                    hay[i] = b'x';
                }
            }
        }
    }

    #[test]
    fn search_unrelated_and_competing_lanes() {
        let table = date_table();
        let mut buf = [b'x'; 256];
        // First and second bytes in unrelated lanes, then two overlapping
        // pairs and a final first byte: only the first real pair counts.
        buf[3] = b'0';
        buf[8] = b'/';
        buf[31..34].copy_from_slice(b"987");
        buf[255] = b'9';
        check(&table, &buf);
        assert_eq!(memclass_pair(&table, &buf), Some(31));
    }

    #[test]
    fn search_random_tables_and_haystacks() {
        let mut next = lcg(0xDEAD_BEEF);
        for round in 0..60 {
            let products: Vec<_> = (0..1 + round % 10)
                .map(|_| {
                    let first = set_of((0..1 + next() % 3).map(|_| next() as u8));
                    let second = set_of((0..1 + next() % 40).map(|_| next() as u8));
                    (first, second)
                })
                .collect();
            let table = MemclassPairTable::from_products(&products);
            // Bytes drawn from a small alphabet, so pairs occur.
            let alphabet: Vec<u8> = (0..12).map(|_| next() as u8).collect();
            let hay: Vec<u8> = (0..300).map(|_| alphabet[next() as usize % 12]).collect();
            for start in 0..40 {
                for end in (start..hay.len()).step_by(3) {
                    check(&table, &hay[start..end]);
                }
            }
        }
    }

    /// The first index `memclass_pair_at` must return, by the definition.
    fn expected_at(table: &MemclassPairTable, distance: usize, hay: &[u8]) -> Option<usize> {
        (0..hay.len()).find(|&i| {
            table.contains_first(hay[i])
                && match hay.get(i + distance) {
                    Some(&b) => table.contains(hay[i], b),
                    None => true,
                }
        })
    }

    /// Every path of `memclass_pair_at` that can take `hay`, against the
    /// definition, and `memclass_pair` at distance 1.
    fn check_at(table: &MemclassPairTable, distance: u8, hay: &[u8]) {
        let d = usize::from(distance);
        let want = expected_at(table, d, hay);
        let what = format!("distance {distance} {hay:?}");
        assert_eq!(
            memclass_pair_at(table, distance, hay),
            want,
            "dispatch {what}"
        );
        assert_eq!(
            memclass_pair_at_scalar(table, distance, hay),
            want,
            "scalar {what}"
        );
        if distance == 1 {
            assert_eq!(memclass_pair(table, hay), want, "memclass_pair {what}");
            return;
        }
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("ssse3") {
                // SAFETY: SSSE3 detected at runtime.
                let got = unsafe { imp::memclass_pair_at_ssse3(table, d, hay) };
                assert_eq!(got, want, "ssse3 {what}");
            }
            if hay.len() >= 32 + d && is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime; the haystack is long enough.
                let got = unsafe { imp::memclass_pair_at_avx2(table, d, hay) };
                assert_eq!(got, want, "avx2 {what}");
            }
        }
    }

    /// Exact pairs, either case (several buckets), a widened class and
    /// bytes from 0x80, each with four bytes for dense haystacks: the
    /// first and second bytes of a pair, another first byte, and a byte
    /// that begins no pair.
    fn tables_at() -> [(MemclassPairTable, [u8; 4]); 4] {
        let either = |b: u8| set_of([b.to_ascii_lowercase(), b.to_ascii_uppercase()]);
        [
            (
                MemclassPairTable::from_products(&[(set_of(*b"f"), set_of(*b"o"))]),
                *b"foFx",
            ),
            (
                MemclassPairTable::from_products(&[
                    (either(b's'), either(b'e')),
                    (either(b'u'), either(b'n')),
                    (either(b'i'), either(b'n')),
                ]),
                *b"SeIx",
            ),
            (
                MemclassPairTable::from_products(
                    &(0..10u8)
                        .map(|i| (set_of([b'0' + i]), set_of([b'a' + i])))
                        .collect::<Vec<_>>(),
                ),
                *b"3d4x",
            ),
            (
                MemclassPairTable::from_products(&[
                    (set_of([0xC6, 0x80]), set_of([0xEF, 0xFF])),
                    (set_of([0xF3]), set_of([0x81])),
                ]),
                // 0x46 shares a low nibble with 0xC6 and begins nothing.
                [0xC6, 0xEF, 0xF3, 0x46],
            ),
        ]
    }

    /// Every length to 100, then lengths around 128 + distance.
    fn planted_lengths() -> impl Iterator<Item = usize> {
        (0..=100).chain([127, 128, 129, 130, 136, 142, 143, 144, 159, 160, 175])
    }

    #[test]
    #[should_panic(expected = "pair distance 0")]
    fn search_at_distance_zero() {
        memclass_pair_at(&date_table(), 0, b"12");
    }

    #[test]
    #[should_panic(expected = "pair distance 16")]
    fn search_at_distance_too_far() {
        memclass_pair_at(&date_table(), MAX_PAIR_DISTANCE + 1, b"12");
    }

    /// Every length to 100 at every offset to 31, every distance, on bytes
    /// where pairs and partial pairs are frequent.
    #[test]
    fn search_at_every_length_offset_and_distance() {
        let mut next = lcg(0x5EED);
        let alphabet = b"fFoOsSeEnN0a5fx\xC6\xEF\x80\xFF\xF3\x81\x46";
        let buf: Vec<u8> = (0..132)
            .map(|_| alphabet[next() as usize % alphabet.len()])
            .collect();
        for (table, _) in tables_at() {
            for distance in 1..=MAX_PAIR_DISTANCE {
                for start in 0..32 {
                    for len in 0..=100 {
                        check_at(&table, distance, &buf[start..start + len]);
                    }
                }
            }
        }
    }

    /// A pair planted at each position in turn, then a first byte alone and
    /// a second byte alone, in a haystack where no byte begins a pair.
    #[test]
    fn search_at_planted_bytes() {
        let table = MemclassPairTable::from_products(&[(set_of(*b"fF"), set_of(*b"oO"))]);
        let mut buf = [b'Z'; 208];
        for distance in 1..=MAX_PAIR_DISTANCE {
            let d = usize::from(distance);
            for len in planted_lengths() {
                let start = (len * 7 + d) % 32;
                let hay = &mut buf[start..start + len];
                check_at(&table, distance, hay);
                for i in 0..len {
                    hay[i] = b'F';
                    check_at(&table, distance, hay);
                    if i + d < len {
                        hay[i + d] = b'o';
                        check_at(&table, distance, hay);
                        hay[i + d] = b'Z';
                    }
                    hay[i] = b'O';
                    check_at(&table, distance, hay);
                    hay[i] = b'Z';
                }
            }
        }
    }

    /// A class that takes zero, on haystacks without it: the lanes a short
    /// haystack's vectors are padded with are zero, and must never be
    /// reported.
    #[test]
    fn search_at_zero_padding() {
        let table = MemclassPairTable::from_products(&[(set_of(0..16), set_of(0..16))]);
        let mut buf = [b'A'; 72];
        for distance in 1..=MAX_PAIR_DISTANCE {
            for start in 0..16 {
                for len in 0..=40 {
                    let hay = &mut buf[start..start + len];
                    check_at(&table, distance, hay);
                    assert_eq!(memclass_pair_at(&table, distance, hay), None);
                    for i in 0..len {
                        hay[i] = 0x05;
                        check_at(&table, distance, hay);
                        hay[i] = b'A';
                    }
                }
            }
        }
    }

    proptest::proptest! {
        /// Haystacks of the four bytes of a table (see [`tables_at`]):
        /// candidates are dense and partial pairs common.
        #[test]
        fn search_at_dense_haystacks(
            table in 0..4usize,
            distance in 1..=MAX_PAIR_DISTANCE,
            picks in proptest::collection::vec(0..4usize, 0..200),
        ) {
            let (table, alphabet) = &tables_at()[table];
            let hay: Vec<u8> = picks.iter().map(|&k| alphabet[k]).collect();
            check_at(table, distance, &hay);
        }
    }

    #[test]
    fn search_endpoint_bytes() {
        let products = [
            (set_of([0x00, 0xFF]), set_of([0x7F, 0x80])),
            (set_of([0x80]), set_of([0x00])),
        ];
        let table = MemclassPairTable::from_products(&products);
        assert!(accepted(&table, &products).1);
        for len in 0..=70 {
            for (a, b) in [(0x00, 0x7F), (0xFF, 0x80), (0x80, 0x00)] {
                for at in 0..len {
                    let mut hay = vec![0x41; len];
                    hay[at] = a;
                    if at + 1 < len {
                        hay[at + 1] = b;
                    }
                    check(&table, &hay);
                }
            }
        }
    }
}
