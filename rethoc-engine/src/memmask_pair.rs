//! SIMD-accelerated search for two masked bytes a fixed distance apart.
//!
//! `memmask_pair(pair, haystack)` finds the first index `i` such that
//! `haystack[i]` passes the pair's first test and either
//! `haystack[i + distance]` passes its second test, or `i + distance` is
//! past the end of the haystack: the second byte may be in the next chunk
//! of a stream, so the position cannot be ruled out.
//!
//! A test is `(byte & mask) == value`: one exact byte under the mask
//! `0xFF`, an ASCII letter in either case under `0xDF`, and in general the
//! bytes that differ from `value` only in the bits the mask clears.  Two
//! positions of a literal make candidates rare, and a letter in either
//! case costs no more than an exact byte.
//!
//! **Kernel**: two unaligned loads per vector, at `p` and
//! `p + distance`; each is ANDed with its mask and compared with its value,
//! and the two results are ANDed.  With AVX2, two vectors per iteration
//! share one branch.  The last full vector overlaps the one before it, and the last
//! `distance` positions, whose second byte is not in the haystack, take
//! the first test alone on the vector that ends at the end of the
//! haystack.  A [`MaskedPair`] keeps its masks and values broadcast to a
//! vector, so that a call on a short haystack does not broadcast them.
//!
//! Provides SSE2/AVX2 paths on x86_64 and a byte loop elsewhere.

use std::fmt;

/// The largest distance between the two bytes of a [`MaskedPair`].
pub const MAX_PAIR_DISTANCE: u8 = 15;

/// One byte test: a byte passes iff `byte & mask == value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaskedByte {
    mask: u8,
    value: u8,
}

impl MaskedByte {
    /// The test `byte & mask == value`.  `None` if no byte passes it
    /// (`value` has a bit the mask clears) or every byte does (the mask
    /// is zero).
    pub const fn new(mask: u8, value: u8) -> Option<Self> {
        if mask == 0 || value & !mask != 0 {
            None
        } else {
            Some(Self { mask, value })
        }
    }

    /// The test passed by `byte` alone.
    pub const fn exact(byte: u8) -> Self {
        Self {
            mask: 0xFF,
            value: byte,
        }
    }

    /// The test passed by `letter` in either ASCII case; by `letter` alone
    /// if it is not an ASCII letter.
    pub const fn ascii_caseless(letter: u8) -> Self {
        if letter.is_ascii_alphabetic() {
            Self {
                mask: !0x20,
                value: letter & !0x20,
            }
        } else {
            Self::exact(letter)
        }
    }

    /// The bits a byte is tested on.
    pub const fn mask(self) -> u8 {
        self.mask
    }

    /// The value those bits must have.
    pub const fn value(self) -> u8 {
        self.value
    }

    /// Whether `byte` passes the test.
    #[inline]
    pub const fn matches(self, byte: u8) -> bool {
        byte & self.mask == self.value
    }
}

/// Two byte tests, the second `distance` bytes after the first.
///
/// 160 bytes: the tests are kept in the form the search loads them in.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C, align(32))]
pub struct MaskedPair {
    /// The first test's mask and value, then the second's, each repeated
    /// over a 32-byte vector.
    splats: [[u8; 32]; 4],
    distance: u8,
}

impl MaskedPair {
    /// `None` unless `distance` is 1 to [`MAX_PAIR_DISTANCE`].
    pub const fn new(first: MaskedByte, second: MaskedByte, distance: u8) -> Option<Self> {
        if distance == 0 || distance > MAX_PAIR_DISTANCE {
            None
        } else {
            Some(Self {
                splats: [
                    [first.mask; 32],
                    [first.value; 32],
                    [second.mask; 32],
                    [second.value; 32],
                ],
                distance,
            })
        }
    }

    /// The test of the byte at a reported position.
    pub const fn first(&self) -> MaskedByte {
        MaskedByte {
            mask: self.splats[0][0],
            value: self.splats[1][0],
        }
    }

    /// The test of the byte `distance` later.
    pub const fn second(&self) -> MaskedByte {
        MaskedByte {
            mask: self.splats[2][0],
            value: self.splats[3][0],
        }
    }

    /// How many bytes after the first one the second one is.
    pub const fn distance(&self) -> u8 {
        self.distance
    }
}

impl fmt::Debug for MaskedPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaskedPair")
            .field("first", &self.first())
            .field("second", &self.second())
            .field("distance", &self.distance)
            .finish()
    }
}

/// Find the first index `i` such that `haystack[i]` passes the first test
/// of `pair` and either `haystack[i + distance]` passes the second, or
/// `i + distance` is not in the haystack.
///
/// Returns `None` if the haystack is empty or there is no such index.
///
/// Uses SIMD acceleration (SSE2/AVX2 on x86_64) when available, falling
/// back to a byte loop for very short haystacks and on other targets.
#[inline]
pub fn memmask_pair(pair: &MaskedPair, haystack: &[u8]) -> Option<usize> {
    imp::memmask_pair(pair, haystack)
}

/// [`memmask_pair`] a byte at a time.
#[doc(hidden)]
pub fn memmask_pair_scalar(pair: &MaskedPair, haystack: &[u8]) -> Option<usize> {
    let (first, second) = (pair.first(), pair.second());
    let distance = usize::from(pair.distance);
    haystack.iter().enumerate().position(|(i, &byte)| {
        first.matches(byte)
            && haystack
                .get(i + distance)
                .is_none_or(|&next| second.matches(next))
    })
}

// ---------------------------------------------------------------------------
// x86_64: SSE2 (16 B) + AVX2 (32 B)
// ---------------------------------------------------------------------------
#[cfg(target_arch = "x86_64")]
mod imp {
    use super::{MaskedPair, memmask_pair_scalar};
    use crate::simd_load::{PARTIAL_MIN, load_partial};
    use core::arch::x86_64::*;

    const SSE2_WIDTH: usize = 16;
    const AVX2_WIDTH: usize = 32;

    /// `u32::MAX << s` by `s`, 0 to 32.  A shift by a variable is three
    /// uops on Haswell (`shl r32, cl`), where the last `distance` lanes
    /// are masked on every call; a load from this table is one.
    static SHL_MAX: [u32; 33] = {
        let mut masks = [0; 33];
        let mut s = 0;
        while s < 32 {
            masks[s] = u32::MAX << s;
            s += 1;
        }
        masks
    };

    #[inline]
    pub(super) fn memmask_pair(pair: &MaskedPair, haystack: &[u8]) -> Option<usize> {
        let len = haystack.len();
        if len < PARTIAL_MIN {
            // A byte loop beats assembling a vector, as for `memrange`.
            return memmask_pair_scalar(pair, haystack);
        }
        if len >= AVX2_WIDTH + usize::from(pair.distance) && is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 detected at runtime; the haystack is long enough.
            return unsafe { memmask_pair_avx2(pair, haystack) };
        }
        memmask_pair_sse2(pair, haystack)
    }

    /// Bit `k` set iff lane `k` of `chunk` passes the test.
    #[inline(always)]
    fn test_sse2(chunk: __m128i, mask: __m128i, value: __m128i) -> u32 {
        // SAFETY: SSE2 is baseline on x86_64; register-only intrinsics.
        unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_and_si128(chunk, mask), value)) as u32 }
    }

    /// 16 positions per vector, two loads.  Up to 16 bytes, two vectors
    /// assembled by [`load_partial`].
    pub(super) fn memmask_pair_sse2(pair: &MaskedPair, haystack: &[u8]) -> Option<usize> {
        let len = haystack.len();
        let distance = usize::from(pair.distance);
        // SAFETY: SSE2 is baseline on x86_64.  The splats are 32 bytes,
        // aligned to 32.  The loop loads `p .. p + 16` and
        // `p + distance .. p + distance + 16` while
        // `p + 16 + distance <= len`; the final loads read
        // `len - 16 - distance .. len` when that is not negative, else
        // `0 .. 16` (`len > 16`), and `len - 16 .. len`.
        unsafe {
            let splat = |k: usize| _mm_load_si128(pair.splats[k].as_ptr().cast());
            let (m1, v1, m2, v2) = (splat(0), splat(1), splat(2), splat(3));
            // The positions among the low `n` lanes whose first byte, in
            // `a`, passes and whose second byte, in `b`, passes or is one
            // of the last `distance` bytes of the haystack (lane `seconds`
            // on).
            let window = |a: __m128i, b: __m128i, seconds: usize, n: usize| {
                let bits = test_sse2(a, m1, v1) & (test_sse2(b, m2, v2) | SHL_MAX[seconds]);
                let bits = bits & !SHL_MAX[n];
                (bits != 0).then(|| bits.trailing_zeros() as usize)
            };
            if len <= SSE2_WIDTH {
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
            let load = |p: usize| _mm_loadu_si128(ptr.add(p).cast());
            if let Some(end) = len.checked_sub(SSE2_WIDTH + distance) {
                let mut p = 0;
                while p <= end {
                    let bits = test_sse2(load(p), m1, v1) & test_sse2(load(p + distance), m2, v2);
                    if bits != 0 {
                        return Some(p + bits.trailing_zeros() as usize);
                    }
                    p += SSE2_WIDTH;
                }
                // The positions up to `len - distance` the loop left: a
                // vector that overlaps the last one.
                let bits = test_sse2(load(end), m1, v1) & test_sse2(load(end + distance), m2, v2);
                if bits != 0 {
                    return Some(end + bits.trailing_zeros() as usize);
                }
            } else if let Some(hit) = window(
                load(0),
                load_partial(&haystack[distance..]),
                len - distance,
                SSE2_WIDTH,
            ) {
                // Fewer than 16 positions have a second byte: the first
                // vector, the others' second bytes taken as passing.
                return Some(hit);
            }
            // The last `distance` positions, the first test alone.
            let last = len - SSE2_WIDTH;
            let bits = test_sse2(load(last), m1, v1) & SHL_MAX[SSE2_WIDTH - distance];
            (bits != 0).then(|| last + bits.trailing_zeros() as usize)
        }
    }

    /// 32 positions per vector, two loads; for at least `32 + distance`
    /// bytes.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn memmask_pair_avx2(pair: &MaskedPair, haystack: &[u8]) -> Option<usize> {
        let len = haystack.len();
        let distance = usize::from(pair.distance);
        debug_assert!(len >= AVX2_WIDTH + distance);
        let end = len - AVX2_WIDTH - distance;
        // SAFETY: AVX2 is enabled on this function.  The splats are 32
        // bytes, aligned to 32.  Loads at `p` and `p + distance` read
        // `p .. p + distance + 32`, within `haystack` while `p <= end`,
        // which holds for every vector the loops test and for the final
        // pair; the last load reads `len - 32 .. len`.
        unsafe {
            let splat = |k: usize| _mm256_load_si256(pair.splats[k].as_ptr().cast());
            let (m1, v1, m2, v2) = (splat(0), splat(1), splat(2), splat(3));
            let ptr = haystack.as_ptr();
            let test = |p: usize, mask: __m256i, value: __m256i| {
                let chunk = _mm256_loadu_si256(ptr.add(p).cast());
                _mm256_cmpeq_epi8(_mm256_and_si256(chunk, mask), value)
            };
            let pairs = |p: usize| _mm256_and_si256(test(p, m1, v1), test(p + distance, m2, v2));
            let bits = |lanes: __m256i| _mm256_movemask_epi8(lanes) as u32;
            let mut p = 0;
            // Two vectors per iteration, one branch.
            if let Some(end2) = end.checked_sub(AVX2_WIDTH) {
                while p <= end2 {
                    let (a, b) = (pairs(p), pairs(p + AVX2_WIDTH));
                    if bits(_mm256_or_si256(a, b)) != 0 {
                        let hits = bits(a);
                        return Some(if hits != 0 {
                            p + hits.trailing_zeros() as usize
                        } else {
                            p + AVX2_WIDTH + bits(b).trailing_zeros() as usize
                        });
                    }
                    p += 2 * AVX2_WIDTH;
                }
            }
            // At most one vector before the final one, so this runs at most
            // once.  It is a `while` and not an `if` for the code it gives
            // the loop above: with `if p < end`, LLVM put a `mov` between
            // that loop's `cmp` and `jae`, which then do not fuse, and a
            // search over 1 MiB was 5% slower (22.4 against 23.5 GiB/s).
            while p <= end {
                let hits = bits(pairs(p));
                if hits != 0 {
                    return Some(p + hits.trailing_zeros() as usize);
                }
                p += AVX2_WIDTH;
            }
            // The positions up to `len - distance` left: a vector that
            // overlaps the last one.
            let hits = bits(pairs(end));
            if hits != 0 {
                return Some(end + hits.trailing_zeros() as usize);
            }
            // The last `distance` positions, the first test alone.
            let last = len - AVX2_WIDTH;
            let hits = bits(test(last, m1, v1)) & SHL_MAX[AVX2_WIDTH - distance];
            (hits != 0).then(|| last + hits.trailing_zeros() as usize)
        }
    }
}

// ---------------------------------------------------------------------------
// Other targets: the byte loop
// ---------------------------------------------------------------------------
#[cfg(not(target_arch = "x86_64"))]
mod imp {
    use super::{MaskedPair, memmask_pair_scalar};

    #[inline]
    pub(super) fn memmask_pair(pair: &MaskedPair, haystack: &[u8]) -> Option<usize> {
        memmask_pair_scalar(pair, haystack)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The first index the search must return, by the definition.
    fn expected(pair: &MaskedPair, hay: &[u8]) -> Option<usize> {
        let distance = usize::from(pair.distance());
        (0..hay.len()).find(|&i| {
            pair.first().matches(hay[i])
                && match hay.get(i + distance) {
                    Some(&b) => pair.second().matches(b),
                    None => true,
                }
        })
    }

    /// Every path that can take `hay`, against the definition.
    fn check(pair: &MaskedPair, hay: &[u8]) {
        let want = expected(pair, hay);
        assert_eq!(memmask_pair(pair, hay), want, "dispatch {pair:?} {hay:?}");
        assert_eq!(
            memmask_pair_scalar(pair, hay),
            want,
            "scalar {pair:?} {hay:?}"
        );
        #[cfg(target_arch = "x86_64")]
        {
            let got = imp::memmask_pair_sse2(pair, hay);
            assert_eq!(got, want, "sse2 {pair:?} {hay:?}");
            let distance = usize::from(pair.distance());
            if hay.len() >= 32 + distance && is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime; the haystack is long enough.
                let got = unsafe { imp::memmask_pair_avx2(pair, hay) };
                assert_eq!(got, want, "avx2 {pair:?} {hay:?}");
            }
        }
    }

    /// The tests the searches are checked with: exact, either case, and
    /// a mask that clears several bits (`0` to `?`, and `p` to `\x7f`).
    fn tests() -> [(MaskedByte, MaskedByte); 3] {
        [
            (MaskedByte::exact(b'f'), MaskedByte::exact(b'o')),
            (
                MaskedByte::ascii_caseless(b'f'),
                MaskedByte::ascii_caseless(b'O'),
            ),
            (
                MaskedByte::new(0xF0, 0x30).unwrap(),
                MaskedByte::new(0xF0, 0x70).unwrap(),
            ),
        ]
    }

    #[test]
    fn masked_byte_constructors() {
        assert_eq!(MaskedByte::new(0, 0), None);
        assert_eq!(MaskedByte::new(0xF0, 0x01), None);
        let exact = MaskedByte::exact(b'q');
        assert!((0..=255).all(|b| exact.matches(b) == (b == b'q')));
        let caseless = MaskedByte::ascii_caseless(b'q');
        assert_eq!(caseless, MaskedByte::ascii_caseless(b'Q'));
        assert!((0..=255).all(|b| caseless.matches(b) == b.eq_ignore_ascii_case(&b'q')));
        // Not a letter: the byte alone, though `[` and `{` differ in 0x20.
        assert_eq!(MaskedByte::ascii_caseless(b'['), MaskedByte::exact(b'['));
        let digits = MaskedByte::new(0xF0, 0x30).unwrap();
        assert!((0..=255).all(|b| digits.matches(b) == (0x30..=0x3F).contains(&b)));
    }

    #[test]
    fn masked_pair_keeps_its_tests() {
        let (a, b) = (MaskedByte::ascii_caseless(b'x'), MaskedByte::exact(b'!'));
        let pair = MaskedPair::new(a, b, 7).unwrap();
        assert_eq!((pair.first(), pair.second(), pair.distance()), (a, b, 7));
        assert_eq!(std::mem::align_of::<MaskedPair>(), 32);
        assert_eq!(
            format!("{pair:?}"),
            "MaskedPair { first: MaskedByte { mask: 223, value: 88 }, \
             second: MaskedByte { mask: 255, value: 33 }, distance: 7 }"
        );
    }

    #[test]
    fn masked_pair_distance() {
        let (a, b) = (MaskedByte::exact(b'a'), MaskedByte::exact(b'b'));
        assert_eq!(MaskedPair::new(a, b, 0), None);
        assert_eq!(MaskedPair::new(a, b, MAX_PAIR_DISTANCE + 1), None);
        assert_eq!(
            MaskedPair::new(a, b, MAX_PAIR_DISTANCE).unwrap().distance(),
            15
        );
    }

    #[test]
    fn search_empty_and_last_bytes() {
        let pair = MaskedPair::new(MaskedByte::exact(b'f'), MaskedByte::exact(b'o'), 3).unwrap();
        assert_eq!(memmask_pair(&pair, b""), None);
        assert_eq!(memmask_pair(&pair, b"f"), Some(0));
        // The second byte is in the haystack and fails.
        assert_eq!(memmask_pair(&pair, b"fxxx"), None);
        // It is not: the last three positions are candidates.
        assert_eq!(memmask_pair(&pair, b"xxfxx"), Some(2));
        assert_eq!(memmask_pair(&pair, b"fxxo"), Some(0));
    }

    /// Every length to 100 at every offset to 31, every distance, on bytes
    /// where both tests pass often.
    #[test]
    fn search_every_length_offset_and_distance() {
        let mut state = 0x2545_F491u32;
        let buf: Vec<u8> = (0..132)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                b"fFoOx0p"[(state >> 24) as usize % 7]
            })
            .collect();
        for (first, second) in tests() {
            for distance in 1..=MAX_PAIR_DISTANCE {
                let pair = MaskedPair::new(first, second, distance).unwrap();
                for start in 0..32 {
                    for len in 0..=100 {
                        check(&pair, &buf[start..start + len]);
                    }
                }
            }
        }
    }

    /// Every length to 100, then lengths around 128 + distance, where the
    /// two-vector loop of AVX2 runs a second time.
    fn planted_lengths() -> impl Iterator<Item = usize> {
        (0..=100).chain([127, 128, 129, 130, 136, 142, 143, 144, 159, 160, 175])
    }

    /// A pair planted at each position in turn, then a first byte alone
    /// and a second byte alone, in a haystack where no test passes.
    #[test]
    fn search_planted_bytes() {
        let mut buf = [b'Z'; 208];
        for (first, second) in tests() {
            let (a, b) = (first.value(), second.value());
            for distance in 1..=MAX_PAIR_DISTANCE {
                let pair = MaskedPair::new(first, second, distance).unwrap();
                let d = usize::from(distance);
                for len in planted_lengths() {
                    let start = (len * 7 + d) % 32;
                    let hay = &mut buf[start..start + len];
                    check(&pair, hay);
                    for i in 0..len {
                        // A first byte alone: reported in the last
                        // `distance` positions only.
                        hay[i] = a;
                        check(&pair, hay);
                        if i + d < len {
                            hay[i + d] = b;
                            check(&pair, hay);
                            hay[i + d] = b'Z';
                        }
                        // A second byte alone: never reported.
                        hay[i] = b;
                        check(&pair, hay);
                        hay[i] = b'Z';
                    }
                }
            }
        }
    }

    #[test]
    fn search_endpoint_bytes() {
        for (a, b) in [(0x00, 0xFF), (0xFF, 0x00), (0x80, 0x7F)] {
            let pair = MaskedPair::new(MaskedByte::exact(a), MaskedByte::exact(b), 2).unwrap();
            for len in 0..=70 {
                for at in 0..len {
                    let mut hay = vec![0x41; len];
                    hay[at] = a;
                    if at + 2 < len {
                        hay[at + 2] = b;
                    }
                    check(&pair, &hay);
                }
            }
        }
    }

    /// Tests that zero passes, on haystacks without it: the lanes a short
    /// haystack's vectors are padded with are zero, and must never be
    /// reported.
    #[test]
    fn search_zero_padding() {
        let zero_tests = [
            (MaskedByte::exact(0), MaskedByte::exact(0)),
            (
                MaskedByte::new(0xF0, 0).unwrap(),
                MaskedByte::new(0xF0, 0).unwrap(),
            ),
        ];
        let mut buf = [b'A'; 72];
        for (first, second) in zero_tests {
            for distance in 1..=MAX_PAIR_DISTANCE {
                let pair = MaskedPair::new(first, second, distance).unwrap();
                for start in 0..16 {
                    for len in 0..=40 {
                        let hay = &mut buf[start..start + len];
                        check(&pair, hay);
                        assert_eq!(memmask_pair(&pair, hay), None);
                        for i in 0..len {
                            hay[i] = 0x05;
                            check(&pair, hay);
                            hay[i] = b'A';
                        }
                    }
                }
            }
        }
    }

    proptest! {
        /// Haystacks of four bytes: the pair's two values, a byte that
        /// passes the first test through the bits its mask clears, and a
        /// byte that passes neither.  Candidates are dense and partial
        /// hits common.
        #[test]
        fn search_dense_haystacks(
            test in 0..3usize,
            distance in 1..=MAX_PAIR_DISTANCE,
            picks in proptest::collection::vec(0..4usize, 0..200),
        ) {
            let (first, second) = tests()[test];
            let alphabet = [
                first.value(),
                second.value(),
                first.value() | !first.mask(),
                b'Z',
            ];
            let hay: Vec<u8> = picks.iter().map(|&k| alphabet[k]).collect();
            check(&MaskedPair::new(first, second, distance).unwrap(), &hay);
        }
    }
}
