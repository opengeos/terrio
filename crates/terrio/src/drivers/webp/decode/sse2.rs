//! The SSE2 instructions the decoder uses, as safe functions: every x86-64 CPU has SSE2.

use std::arch::x86_64 as arch;
pub(super) use std::arch::x86_64::__m128i;

/// Instructions on values, named as the intrinsics they are.
macro_rules! instructions {
    ($($name:ident $(<$shift:ident>)? ($($v:ident: $t:ty),*) -> $r:ty;)*) => {$(
        #[inline(always)]
        pub(super) fn $name $(<const $shift: i32>)? ($($v: $t),*) -> $r {
            // SAFETY: SSE2 is part of x86-64, and the instruction only takes values.
            unsafe { arch::$name $(::<$shift>)? ($($v),*) }
        }
    )*};
}

instructions! {
    _mm_add_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_adds_epi8(a: __m128i, b: __m128i) -> __m128i;
    _mm_adds_epu8(a: __m128i, b: __m128i) -> __m128i;
    _mm_and_si128(a: __m128i, b: __m128i) -> __m128i;
    _mm_andnot_si128(a: __m128i, b: __m128i) -> __m128i;
    _mm_avg_epu8(a: __m128i, b: __m128i) -> __m128i;
    _mm_cmpeq_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_cmpeq_epi8(a: __m128i, b: __m128i) -> __m128i;
    _mm_cvtsi128_si32(a: __m128i) -> i32;
    _mm_cvtsi128_si64(a: __m128i) -> i64;
    _mm_cvtsi32_si128(a: i32) -> __m128i;
    _mm_cvtsi64_si128(a: i64) -> __m128i;
    _mm_max_epu8(a: __m128i, b: __m128i) -> __m128i;
    _mm_movemask_epi8(a: __m128i) -> i32;
    _mm_mulhi_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_mulhi_epu16(a: __m128i, b: __m128i) -> __m128i;
    _mm_or_si128(a: __m128i, b: __m128i) -> __m128i;
    _mm_packs_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_packus_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_set1_epi16(a: i16) -> __m128i;
    _mm_set1_epi8(a: i8) -> __m128i;
    _mm_set_epi64x(a: i64, b: i64) -> __m128i;
    _mm_setzero_si128() -> __m128i;
    _mm_slli_epi16<N>(a: __m128i) -> __m128i;
    _mm_srai_epi16<N>(a: __m128i) -> __m128i;
    _mm_srli_epi16<N>(a: __m128i) -> __m128i;
    _mm_sub_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_sub_epi8(a: __m128i, b: __m128i) -> __m128i;
    _mm_subs_epi8(a: __m128i, b: __m128i) -> __m128i;
    _mm_subs_epu16(a: __m128i, b: __m128i) -> __m128i;
    _mm_subs_epu8(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpackhi_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpackhi_epi32(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpackhi_epi64(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpackhi_epi8(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpacklo_epi16(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpacklo_epi32(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpacklo_epi64(a: __m128i, b: __m128i) -> __m128i;
    _mm_unpacklo_epi8(a: __m128i, b: __m128i) -> __m128i;
    _mm_xor_si128(a: __m128i, b: __m128i) -> __m128i;
}

#[inline(always)]
pub(super) fn load(a: &[u8; 16]) -> __m128i {
    // SAFETY: the array has the 16 bytes read, which need no alignment.
    unsafe { arch::_mm_loadu_si128(a.as_ptr().cast()) }
}

/// Two rows of 8 bytes.
#[inline(always)]
pub(super) fn load2(a: &[u8; 8], b: &[u8; 8]) -> __m128i {
    _mm_set_epi64x(i64::from_le_bytes(*b), i64::from_le_bytes(*a))
}

/// 8 bytes, as 16-bit numbers.
#[inline(always)]
pub(super) fn load_wide(a: &[u8; 8]) -> __m128i {
    _mm_unpacklo_epi8(_mm_cvtsi64_si128(i64::from_le_bytes(*a)), _mm_setzero_si128())
}

/// Four 16-bit numbers.
#[inline(always)]
pub(super) fn load4(a: &[i16; 4]) -> __m128i {
    // SAFETY: the array has the 8 bytes read, which need no alignment.
    unsafe { arch::_mm_loadl_epi64(a.as_ptr().cast()) }
}

#[inline(always)]
pub(super) fn store(to: &mut [u8; 16], v: __m128i) {
    // SAFETY: the array has the 16 bytes written, which need no alignment.
    unsafe { arch::_mm_storeu_si128(to.as_mut_ptr().cast(), v) }
}

/// The first and the last 8 bytes.
#[inline(always)]
pub(super) fn halves(v: __m128i) -> [[u8; 8]; 2] {
    [_mm_cvtsi128_si64(v), _mm_cvtsi128_si64(_mm_unpackhi_epi64(v, v))].map(i64::to_le_bytes)
}
