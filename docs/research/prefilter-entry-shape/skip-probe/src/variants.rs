//! Entry-shape variants of memrange (non-inverted), copied from the engine.
use core::arch::x86_64::*;

#[inline(always)]
unsafe fn t16(c: __m128i, lo: __m128i, hi: __m128i) -> u32 {
    unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_min_epu8(_mm_max_epu8(c, lo), hi), c)) as u32 }
}

#[target_feature(enable = "avx2")]
unsafe fn avx2(lo: u8, hi: u8, h: &[u8]) -> Option<usize> {
    let len = h.len();
    if len < 32 {
        return unsafe { sse2(lo, hi, h) };
    }
    unsafe {
        let ptr = h.as_ptr();
        let (vlo, vhi) = (_mm256_set1_epi8(lo as i8), _mm256_set1_epi8(hi as i8));
        let t = |c: __m256i| _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_min_epu8(_mm256_max_epu8(c, vlo), vhi), c)) as u32;
        let bits = t(_mm256_loadu_si256(ptr.cast()));
        if bits != 0 {
            return Some(bits.trailing_zeros() as usize);
        }
        let mut p = ((ptr as usize + 32) & !31) as *const __m256i;
        let end = ((ptr as usize + len) & !31) as *const __m256i;
        while p < end {
            let bits = t(_mm256_load_si256(p));
            if bits != 0 {
                return Some(p as usize - ptr as usize + bits.trailing_zeros() as usize);
            }
            p = p.add(1);
        }
        let bits = t(_mm256_loadu_si256(ptr.add(len - 32).cast()));
        (bits != 0).then(|| len - 32 + bits.trailing_zeros() as usize)
    }
}

#[target_feature(enable = "sse2")]
unsafe fn sse2(lo: u8, hi: u8, h: &[u8]) -> Option<usize> {
    let len = h.len();
    if len < 16 {
        return h.iter().position(|&b| lo <= b && b <= hi);
    }
    unsafe {
        let ptr = h.as_ptr();
        let (vlo, vhi) = (_mm_set1_epi8(lo as i8), _mm_set1_epi8(hi as i8));
        let bits = t16(_mm_loadu_si128(ptr.cast()), vlo, vhi);
        if bits != 0 {
            return Some(bits.trailing_zeros() as usize);
        }
        let mut p = ((ptr as usize + 16) & !15) as *const __m128i;
        let end = ((ptr as usize + len) & !15) as *const __m128i;
        while p < end {
            let bits = t16(_mm_load_si128(p), vlo, vhi);
            if bits != 0 {
                return Some(p as usize - ptr as usize + bits.trailing_zeros() as usize);
            }
            p = p.add(1);
        }
        let bits = t16(_mm_loadu_si128(ptr.add(len - 16).cast()), vlo, vhi);
        (bits != 0).then(|| len - 16 + bits.trailing_zeros() as usize)
    }
}

#[inline(always)]
fn dispatch(lo: u8, hi: u8, h: &[u8]) -> Option<usize> {
    if h.len() >= 32 && is_x86_feature_detected!("avx2") {
        unsafe { avx2(lo, hi, h) }
    } else {
        unsafe { sse2(lo, hi, h) }
    }
}

/// No inline check: the memclass shape.
#[inline(always)]
pub fn r0(lo: u8, hi: u8, h: &[u8]) -> Option<usize> {
    dispatch(lo, hi, h)
}

/// Inline 32-byte check: two SSE2 vectors, one branch.
#[inline(always)]
pub fn r32(lo: u8, hi: u8, h: &[u8]) -> Option<usize> {
    let Some((first, rest)) = h.split_first_chunk::<32>() else {
        return dispatch(lo, hi, h);
    };
    let bits = unsafe {
        let (vlo, vhi) = (_mm_set1_epi8(lo as i8), _mm_set1_epi8(hi as i8));
        let a = t16(_mm_loadu_si128(first.as_ptr().cast()), vlo, vhi);
        let b = t16(_mm_loadu_si128(first.as_ptr().add(16).cast()), vlo, vhi);
        a | (b << 16)
    };
    if bits != 0 {
        return Some(bits.trailing_zeros() as usize);
    }
    dispatch(lo, hi, rest).map(|i| 32 + i)
}
