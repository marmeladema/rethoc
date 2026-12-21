//! Loads of a short slice into a vector without reading past its end.
//!
//! A search over fewer bytes than a vector holds can neither load the
//! vector from the slice (the load would read past its end) nor afford a
//! byte-at-a-time loop on every short call, such as one per line of text.
//! [`load_partial`] assembles the bytes in general registers from at most
//! two overlapping loads and moves them to a vector, zero-filling the
//! lanes past the end.

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{__m128i, _mm_set_epi64x};

/// Below this many bytes a byte loop beats [`load_partial`] and one vector
/// test: at 1 byte the vector costs over twice as much, at 4 the two break
/// even.  This also covers the 0 to 3 bytes a search can have left over
/// after its full vectors.
#[cfg(target_arch = "x86_64")]
pub(crate) const PARTIAL_MIN: usize = 4;

/// `u32::MAX << s` by `s`, 0 to 32: the lanes of a movemask from `s` on.
/// A shift by a variable is three uops on Haswell (`shl r32, cl`), and
/// the pair searches mask their last lanes on every call; a load from this
/// table is one.
#[cfg(target_arch = "x86_64")]
pub(crate) static SHL_MAX: [u32; 33] = {
    let mut masks = [0; 33];
    let mut s = 0;
    while s < 32 {
        masks[s] = u32::MAX << s;
        s += 1;
    }
    masks
};

/// The bytes of `hay` (at most 16) in the low lanes of a vector, the
/// other lanes zero.
///
/// From 8 bytes up, two 8-byte loads cover the slice, the second ending at
/// its end and shifted into place; from 4, two 4-byte loads; below that,
/// the first, middle and last bytes, which are all of them.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn load_partial(hay: &[u8]) -> __m128i {
    let len = hay.len();
    debug_assert!(len <= 16);
    let (lo, hi) = if len >= 8 {
        let first = u64::from_le_bytes(hay[..8].try_into().unwrap());
        let last = u64::from_le_bytes(hay[len - 8..].try_into().unwrap());
        // Byte k of `last` is hay[len - 8 + k]; lane 8 + j wants hay[8 + j].
        (first, last.checked_shr(8 * (16 - len) as u32).unwrap_or(0))
    } else if len >= 4 {
        let first = u64::from(u32::from_le_bytes(hay[..4].try_into().unwrap()));
        let last = u64::from(u32::from_le_bytes(hay[len - 4..].try_into().unwrap()));
        (first | (last >> (8 * (8 - len))) << 32, 0)
    } else if len > 0 {
        let byte = |i: usize| u64::from(hay[i]) << (8 * i);
        (byte(0) | byte(len / 2) | byte(len - 1), 0)
    } else {
        (0, 0)
    };
    // SAFETY: SSE2 is baseline on x86_64; this only moves registers.
    unsafe { _mm_set_epi64x(hi as i64, lo as i64) }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::load_partial;
    use core::arch::x86_64::{__m128i, _mm_storeu_si128};

    #[test]
    fn every_length_and_offset() {
        let buf: Vec<u8> = (1..=48).collect();
        for start in 0..16 {
            for len in 0..=16 {
                let hay = &buf[start..start + len];
                let mut out = [0u8; 16];
                // SAFETY: SSE2 is baseline; `out` holds 16 bytes.
                unsafe { _mm_storeu_si128(out.as_mut_ptr().cast::<__m128i>(), load_partial(hay)) };
                let mut expected = [0u8; 16];
                expected[..len].copy_from_slice(hay);
                assert_eq!(out, expected, "start {start}, len {len}");
            }
        }
    }
}
