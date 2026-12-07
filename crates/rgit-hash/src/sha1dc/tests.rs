// SPDX-License-Identifier: MIT

use sha1::Digest as _;

use super::*;

/// Deterministic pseudo-random bytes (xorshift64).
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn reference(data: &[u8]) -> ([u8; 20], bool) {
    let mut h = sha1_checked::Sha1::builder().safe_hash(false).build();
    sha1_checked::Digest::update(&mut h, data);
    let r = h.try_finalize();
    ((*r.hash()).into(), r.has_collision())
}

fn ours(data: &[u8], split: usize) -> ([u8; 20], bool) {
    let mut h = Sha1Dc::new();
    for part in data.chunks(split.max(1)) {
        h.update(part);
    }
    h.finalize()
}

#[test]
fn matches_reference_for_all_short_lengths() {
    let data = noise(1, 300);
    for len in 0..=data.len() {
        let want = reference(&data[..len]);
        assert_eq!(ours(&data[..len], len), want, "len {len}");
        assert_eq!(ours(&data[..len], 7), want, "len {len}, split 7");
        assert_eq!(want.0, <[u8; 20]>::from(sha1::Sha1::digest(&data[..len])));
    }
}

#[test]
fn matches_reference_for_long_input() {
    // About 16k blocks of random data: a few percent of them pass the
    // unavoidable bit conditions of some disturbance vector and take the
    // checked path, the rest the plain one.
    let data = noise(2, (1 << 20) + 37);
    let want = reference(&data);
    assert!(!want.1);
    for split in [data.len(), 64 * 8, 64 * 3 + 5, 4096, 100_003] {
        assert_eq!(ours(&data, split), want, "split {split}");
    }
}

#[test]
fn structured_input_matches_reference() {
    // Long runs of equal bytes and text take other paths through the bit
    // conditions than random data.
    let mut data = Vec::new();
    for i in 0..20_000u32 {
        data.extend_from_slice(format!("line {i} of some text\n").as_bytes());
        data.extend(std::iter::repeat_n((i % 7) as u8, (i % 97) as usize));
    }
    assert_eq!(ours(&data, data.len()), reference(&data));
}

/// Every SIMD backend computes the same masks as the scalar one, for every
/// group size up to its lane count.
#[test]
fn lane_backends_agree_with_scalar() {
    let data = noise(3, 64 * 8 * 2000);
    let blocks = data.as_chunks::<64>().0;
    let mut hits = 0;
    let scalar = |b: &[u8; 64]| {
        let mut m = [0u32; 1];
        lanes::scalar::masks(core::slice::from_ref(b), &mut m);
        m[0]
    };
    for (n, group) in blocks.chunks(8).enumerate() {
        let want: Vec<u32> = group.iter().map(scalar).collect();
        hits += want.iter().filter(|&&m| m != 0).count();
        let take = 1 + n % group.len();
        #[cfg(target_arch = "x86_64")]
        {
            let mut m = [0u32; 4];
            lanes::sse2::masks(&group[..take.min(4)], &mut m);
            assert_eq!(&m[..take.min(4)], &want[..take.min(4)]);
            if std::is_x86_feature_detected!("avx2") {
                let mut m = [0u32; 8];
                // SAFETY: the CPU has AVX2.
                unsafe { lanes::avx2::masks(&group[..take], &mut m) };
                assert_eq!(&m[..take], &want[..take]);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            let mut m = [0u32; 4];
            lanes::neon::masks(&group[..take.min(4)], &mut m);
            assert_eq!(&m[..take.min(4)], &want[..take.min(4)]);
        }
    }
    assert!(hits > 100, "{hits}");
}
