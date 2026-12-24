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

/// What the decoder does otherwise on a newer CPU.
pub(super) trait Cpu: Copy {
    /// Writes four RGBA pixels as RGB, and 4 bytes of any value after them.
    fn store_rgb(self, to: &mut [u8; 16], rgba: __m128i);
}

/// What every x86-64 CPU has.
#[derive(Clone, Copy)]
pub(super) struct Baseline;

impl Cpu for Baseline {
    #[inline(always)]
    fn store_rgb(self, to: &mut [u8; 16], rgba: __m128i) {
        let mut pixels = [0; 16];
        store(&mut pixels, rgba);
        for (k, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
            to[3 * k..][..4].copy_from_slice(p);
        }
    }
}

/// A CPU with AVX2, SSSE3, BMI1, BMI2 and LZCNT, as those since 2013 to 2015 have.
#[derive(Clone, Copy)]
pub(super) struct Avx2(());

impl Avx2 {
    /// None on another CPU.
    pub(super) fn detect() -> Option<Self> {
        let has = is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("ssse3")
            && is_x86_feature_detected!("bmi1")
            && is_x86_feature_detected!("bmi2")
            && is_x86_feature_detected!("lzcnt");
        has.then_some(Self(()))
    }
}

impl Cpu for Avx2 {
    #[inline(always)]
    fn store_rgb(self, to: &mut [u8; 16], rgba: __m128i) {
        let places = load(&[0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 128, 128, 128, 128]);
        // SAFETY: `detect`, which alone makes `self`, found SSSE3.
        store(to, unsafe { arch::_mm_shuffle_epi8(rgba, places) });
    }
}
