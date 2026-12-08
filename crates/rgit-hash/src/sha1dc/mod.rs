// SPDX-License-Identifier: MIT

//! SHA-1 with collision detection (issue #598).
//!
//! The result is the one of sha1collisiondetection (Stevens and Shumow,
//! "Speeding up detection of SHA-1 collision attacks using unavoidable
//! attack conditions", 2017), which git uses by default: the plain SHA-1
//! digest, and whether any block matched one of the 32 disturbance vectors
//! of the known attacks. The work is split differently:
//!
//! - The unavoidable bit conditions depend on the message only, so they are
//!   tested for several blocks at once with SIMD ([`lanes`]).
//! - Blocks that pass the test (all but a few percent of random data) are
//!   compressed by the `sha1` crate, which uses the SHA extensions of the
//!   CPU when it has them (runtime detection).
//! - A block that fails it is compressed again in software, keeping the
//!   states the recompression needs ([`steps`]), and checked against every
//!   disturbance vector it matched, exactly as in the reference code.

mod dvs;
mod lanes;
mod steps;

use sha1::digest::generic_array::GenericArray;

const INITIAL: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];

/// Incremental collision-detecting SHA-1.
#[derive(Clone)]
pub(crate) struct Sha1Dc {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    len: u64,
    collision: bool,
}

impl Sha1Dc {
    pub(crate) fn new() -> Sha1Dc {
        Sha1Dc {
            state: INITIAL,
            buf: [0; 64],
            buf_len: 0,
            len: 0,
            collision: false,
        }
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let n = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + n].copy_from_slice(&data[..n]);
            self.buf_len += n;
            data = &data[n..];
            if self.buf_len < 64 {
                return;
            }
            let block = self.buf;
            self.blocks(&[block]);
            self.buf_len = 0;
        }
        let (blocks, rest) = data.as_chunks::<64>();
        if !blocks.is_empty() {
            self.blocks(blocks);
        }
        self.buf[..rest.len()].copy_from_slice(rest);
        self.buf_len = rest.len();
    }

    /// The digest, and whether a collision attack was detected.
    pub(crate) fn finalize(mut self) -> ([u8; 20], bool) {
        let mut tail = [0u8; 128];
        tail[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
        tail[self.buf_len] = 0x80;
        let n = if self.buf_len < 56 { 64 } else { 128 };
        tail[n - 8..n].copy_from_slice(&self.len.wrapping_mul(8).to_be_bytes());
        self.blocks(tail[..n].as_chunks::<64>().0);
        let mut out = [0u8; 20];
        for (o, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *o = s.to_be_bytes();
        }
        (out, self.collision)
    }

    fn blocks(&mut self, blocks: &[[u8; 64]]) {
        self.collision |= compress(&mut self.state, blocks);
    }
}

/// Compress `blocks` into `state`; true if one of them carries a collision
/// attack.
fn compress(state: &mut [u32; 5], blocks: &[[u8; 64]]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU has AVX2.
            return unsafe { compress_avx2(state, blocks) };
        }
        compress_lanes::<{ lanes::sse2::L }>(state, blocks, lanes::sse2::masks)
    }
    #[cfg(target_arch = "aarch64")]
    {
        compress_lanes::<{ lanes::neon::L }>(state, blocks, lanes::neon::masks)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        compress_lanes::<{ lanes::scalar::L }>(state, blocks, lanes::scalar::masks)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn compress_avx2(state: &mut [u32; 5], blocks: &[[u8; 64]]) -> bool {
    // The closure inherits the target features of this function.
    compress_lanes::<{ lanes::avx2::L }>(state, blocks, |b, m| lanes::avx2::masks(b, m))
}

#[inline(always)]
fn compress_lanes<const L: usize>(
    state: &mut [u32; 5],
    blocks: &[[u8; 64]],
    masks: impl Fn(&[[u8; 64]], &mut [u32; L]),
) -> bool {
    let mut found = false;
    let mut mask = [0u32; L];
    for group in blocks.chunks(L) {
        masks(group, &mut mask);
        let mut start = 0;
        for (j, &m) in mask[..group.len()].iter().enumerate() {
            if m != 0 {
                compress_plain(state, &group[start..j]);
                found |= compress_checked(state, &group[j], m);
                start = j + 1;
            }
        }
        compress_plain(state, &group[start..]);
    }
    found
}

/// Plain SHA-1 compression (SHA extensions where the CPU has them).
#[inline(always)]
fn compress_plain(state: &mut [u32; 5], blocks: &[[u8; 64]]) {
    for block in blocks {
        sha1::compress(
            state,
            core::slice::from_ref(GenericArray::from_slice(block)),
        );
    }
}

/// Compress one block whose unavoidable bit conditions hold for the
/// disturbance vectors in `mask`, and check it against each of them: a
/// block of a collision attack yields the same chaining value with the
/// vector's message difference applied.
#[cold]
#[inline(never)]
fn compress_checked(state: &mut [u32; 5], block: &[u8; 64], mask: u32) -> bool {
    let mut m = [0u32; 16];
    for (o, word) in m.iter_mut().zip(block.as_chunks::<4>().0) {
        *o = u32::from_be_bytes(*word);
    }
    let mut w = [0u32; 80];
    let mut state_58 = [0u32; 5];
    let mut state_65 = [0u32; 5];
    steps::compression_states(state, &m, &mut w, &mut state_58, &mut state_65);
    let mut w2 = [0u32; 80];
    for (i, (testt, dm)) in dvs::SHA1_DVS.iter().enumerate() {
        if mask & (1 << i) == 0 {
            continue;
        }
        for ((o, a), b) in w2.iter_mut().zip(&w).zip(dm) {
            *o = a ^ b;
        }
        let mut ihv2 = [0u32; 5];
        let mut out = [0u32; 5];
        let from = match testt {
            steps::Testt::T58 => &state_58,
            steps::Testt::T65 => &state_65,
        };
        steps::recompression_step(*testt, &mut ihv2, &mut out, &w2, from);
        if out == *state {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
