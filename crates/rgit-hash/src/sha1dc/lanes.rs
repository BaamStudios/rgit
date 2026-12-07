// SPDX-License-Identifier: MIT

//! The unavoidable bit condition check of several blocks at once.
//!
//! `ubc_check` only reads the expanded message, never the chaining value,
//! so the blocks of one stream can be checked side by side, one block per
//! SIMD lane: 8 with AVX2, 4 with SSE2 (every x86-64 CPU) or NEON (every
//! AArch64 CPU), 1 elsewhere. Each backend defines the lane functions that
//! the generated `ubc_lanes.rs` calls and a `masks` function that returns
//! the disturbance vector mask of every block, as the scalar `ubc_check`
//! of sha1collisiondetection would.

/// Big-endian words of up to `L` blocks, transposed: `out[t][j]` is word
/// `t` of block `j`. Lanes without a block stay zero.
#[inline(always)]
fn load_words<const L: usize>(blocks: &[[u8; 64]]) -> [[u32; L]; 16] {
    let mut out = [[0u32; L]; 16];
    for (j, b) in blocks.iter().enumerate() {
        for (t, word) in b.as_chunks::<4>().0.iter().enumerate() {
            out[t][j] = u32::from_be_bytes(*word);
        }
    }
    out
}

/// One block at a time, for targets without a SIMD backend (and as the
/// reference in tests).
#[cfg_attr(any(target_arch = "x86_64", target_arch = "aarch64"), allow(dead_code))]
pub(super) mod scalar {
    pub(in super::super) const L: usize = 1;
    type V = u32;

    #[inline(always)]
    fn splat(x: u32) -> V {
        x
    }
    #[inline(always)]
    fn xor(a: V, b: V) -> V {
        a ^ b
    }
    #[inline(always)]
    fn and(a: V, b: V) -> V {
        a & b
    }
    #[inline(always)]
    fn or(a: V, b: V) -> V {
        a | b
    }
    #[inline(always)]
    fn not(a: V) -> V {
        !a
    }
    #[inline(always)]
    fn sub(a: V, b: V) -> V {
        a.wrapping_sub(b)
    }
    #[inline(always)]
    fn shr<const N: i32>(a: V) -> V {
        a >> N
    }
    #[inline(always)]
    fn shl<const N: i32>(a: V) -> V {
        a << N
    }
    #[inline(always)]
    fn eq0(a: V) -> V {
        if a == 0 { !0 } else { 0 }
    }
    #[inline(always)]
    fn ne0(a: V) -> V {
        if a != 0 { !0 } else { 0 }
    }

    pub(in super::super) fn masks(blocks: &[[u8; 64]], out: &mut [u32; L]) {
        let m = super::load_words::<L>(blocks);
        let mut w = [0u32; 80];
        for t in 0..16 {
            w[t] = m[t][0];
        }
        for t in 16..80 {
            w[t] = (w[t - 3] ^ w[t - 8] ^ w[t - 14] ^ w[t - 16]).rotate_left(1);
        }
        out[0] = include!("ubc_lanes.rs");
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) mod avx2 {
    use core::arch::x86_64::*;

    pub(in super::super) const L: usize = 8;
    type V = __m256i;

    #[inline]
    #[target_feature(enable = "avx2")]
    fn splat(x: u32) -> V {
        _mm256_set1_epi32(x as i32)
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn xor(a: V, b: V) -> V {
        _mm256_xor_si256(a, b)
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn and(a: V, b: V) -> V {
        _mm256_and_si256(a, b)
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn or(a: V, b: V) -> V {
        _mm256_or_si256(a, b)
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn not(a: V) -> V {
        _mm256_xor_si256(a, _mm256_set1_epi32(-1))
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn sub(a: V, b: V) -> V {
        _mm256_sub_epi32(a, b)
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn shr<const N: i32>(a: V) -> V {
        _mm256_srli_epi32::<N>(a)
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn shl<const N: i32>(a: V) -> V {
        _mm256_slli_epi32::<N>(a)
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn eq0(a: V) -> V {
        _mm256_cmpeq_epi32(a, _mm256_setzero_si256())
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn ne0(a: V) -> V {
        not(eq0(a))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    pub(in super::super) fn masks(blocks: &[[u8; 64]], out: &mut [u32; L]) {
        let m = super::load_words::<L>(blocks);
        let mut w = [_mm256_setzero_si256(); 80];
        for t in 0..16 {
            // SAFETY: `m[t]` is 32 readable bytes; the load is unaligned.
            w[t] = unsafe { _mm256_loadu_si256(m[t].as_ptr().cast()) };
        }
        for t in 16..80 {
            let x = xor(xor(w[t - 3], w[t - 8]), xor(w[t - 14], w[t - 16]));
            w[t] = or(shl::<1>(x), shr::<31>(x));
        }
        let mask: V = include!("ubc_lanes.rs");
        // SAFETY: `out` is 32 writable bytes; the store is unaligned.
        unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), mask) };
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unused_unsafe)]
pub(super) mod sse2 {
    use core::arch::x86_64::*;

    pub(in super::super) const L: usize = 4;
    type V = __m128i;

    // SSE2 is part of x86-64, so the intrinsics are always available (some
    // toolchains still want an `unsafe` block around them).
    #[inline(always)]
    fn splat(x: u32) -> V {
        unsafe { _mm_set1_epi32(x as i32) }
    }
    #[inline(always)]
    fn xor(a: V, b: V) -> V {
        unsafe { _mm_xor_si128(a, b) }
    }
    #[inline(always)]
    fn and(a: V, b: V) -> V {
        unsafe { _mm_and_si128(a, b) }
    }
    #[inline(always)]
    fn or(a: V, b: V) -> V {
        unsafe { _mm_or_si128(a, b) }
    }
    #[inline(always)]
    fn not(a: V) -> V {
        unsafe { _mm_xor_si128(a, _mm_set1_epi32(-1)) }
    }
    #[inline(always)]
    fn sub(a: V, b: V) -> V {
        unsafe { _mm_sub_epi32(a, b) }
    }
    #[inline(always)]
    fn shr<const N: i32>(a: V) -> V {
        unsafe { _mm_srli_epi32::<N>(a) }
    }
    #[inline(always)]
    fn shl<const N: i32>(a: V) -> V {
        unsafe { _mm_slli_epi32::<N>(a) }
    }
    #[inline(always)]
    fn eq0(a: V) -> V {
        unsafe { _mm_cmpeq_epi32(a, _mm_setzero_si128()) }
    }
    #[inline(always)]
    fn ne0(a: V) -> V {
        not(eq0(a))
    }

    pub(in super::super) fn masks(blocks: &[[u8; 64]], out: &mut [u32; L]) {
        let m = super::load_words::<L>(blocks);
        let mut w = [splat(0); 80];
        for t in 0..16 {
            // SAFETY: `m[t]` is 16 readable bytes; the load is unaligned.
            w[t] = unsafe { _mm_loadu_si128(m[t].as_ptr().cast()) };
        }
        for t in 16..80 {
            let x = xor(xor(w[t - 3], w[t - 8]), xor(w[t - 14], w[t - 16]));
            w[t] = or(shl::<1>(x), shr::<31>(x));
        }
        let mask: V = include!("ubc_lanes.rs");
        // SAFETY: `out` is 16 writable bytes; the store is unaligned.
        unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), mask) };
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(unused_unsafe)]
pub(super) mod neon {
    use core::arch::aarch64::*;

    pub(in super::super) const L: usize = 4;
    type V = uint32x4_t;

    // NEON is part of AArch64, so the intrinsics are always available (some
    // toolchains still want an `unsafe` block around them).
    #[inline(always)]
    fn splat(x: u32) -> V {
        unsafe { vdupq_n_u32(x) }
    }
    #[inline(always)]
    fn xor(a: V, b: V) -> V {
        unsafe { veorq_u32(a, b) }
    }
    #[inline(always)]
    fn and(a: V, b: V) -> V {
        unsafe { vandq_u32(a, b) }
    }
    #[inline(always)]
    fn or(a: V, b: V) -> V {
        unsafe { vorrq_u32(a, b) }
    }
    #[inline(always)]
    fn not(a: V) -> V {
        unsafe { vmvnq_u32(a) }
    }
    #[inline(always)]
    fn sub(a: V, b: V) -> V {
        unsafe { vsubq_u32(a, b) }
    }
    #[inline(always)]
    fn shr<const N: i32>(a: V) -> V {
        unsafe { vshrq_n_u32::<N>(a) }
    }
    #[inline(always)]
    fn shl<const N: i32>(a: V) -> V {
        unsafe { vshlq_n_u32::<N>(a) }
    }
    #[inline(always)]
    fn eq0(a: V) -> V {
        unsafe { vceqzq_u32(a) }
    }
    #[inline(always)]
    fn ne0(a: V) -> V {
        unsafe { vtstq_u32(a, a) }
    }

    pub(in super::super) fn masks(blocks: &[[u8; 64]], out: &mut [u32; L]) {
        let m = super::load_words::<L>(blocks);
        let mut w = [splat(0); 80];
        for t in 0..16 {
            // SAFETY: `m[t]` is 16 readable bytes.
            w[t] = unsafe { vld1q_u32(m[t].as_ptr()) };
        }
        for t in 16..80 {
            let x = xor(xor(w[t - 3], w[t - 8]), xor(w[t - 14], w[t - 16]));
            w[t] = or(shl::<1>(x), shr::<31>(x));
        }
        let mask: V = include!("ubc_lanes.rs");
        // SAFETY: `out` is 16 writable bytes.
        unsafe { vst1q_u32(out.as_mut_ptr(), mask) };
    }
}
