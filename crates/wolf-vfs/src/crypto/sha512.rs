//! Custom WolfSha512 digest (UberWolfLib MIT `WolfSha512.hpp`).

const WOLF_SHA512_HPRIME: [u64; 8] = [
    0x1234_5678_9ABC_DEF0,
    0xFEDC_BA98_7654_3210,
    0x0F1E_2D3C_4B5A_6978,
    0x89AB_CDEF_0123_4567,
    0x1357_9BDF_0246_8ACE,
    0xF0E1_D2C3_B4A5_9687,
    0x5A6B_7C8D_9E0F_1A2B,
    0x1A2B_3C4D_5E6F_7890,
];

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Computes the custom WolfSha512 digest as 128 lowercase hex ASCII bytes.
pub fn wolf_sha512_hex(input: &[u8]) -> [u8; 128] {
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let n_blocks = ((895u64.wrapping_sub(bit_len)) % 1024 + bit_len + 129) / 1024;
    let total_words = (n_blocks as usize) * 16;
    let mut padded = vec![0u64; total_words];

    let mut byte_idx = 0usize;
    for word in &mut padded {
        let mut chunk = 0u64;
        for _ in 0..8 {
            chunk <<= 8;
            if byte_idx < input.len() {
                chunk |= u64::from(input[byte_idx]);
            } else if byte_idx == input.len() {
                chunk |= 0x80;
            }
            byte_idx += 1;
        }
        *word = chunk;
    }
    padded[total_words - 2] = 0;
    padded[total_words - 1] = bit_len;

    let mut h = WOLF_SHA512_HPRIME;
    let mut w = [0u64; 80];

    for block in padded.as_chunks::<16>().0 {
        w[..16].copy_from_slice(block);
        for j in 16..80 {
            let s0 = w[j - 15].rotate_right(1) ^ w[j - 15].rotate_right(8) ^ (w[j - 15] >> 7);
            let s1 = w[j - 2].rotate_right(19) ^ w[j - 2].rotate_right(61) ^ (w[j - 2] >> 6);
            w[j] = w[j - 16]
                .wrapping_add(s0)
                .wrapping_add(w[j - 7])
                .wrapping_add(s1);
        }

        let mut s = h;
        for j in 0..80 {
            let big_s1 = s[4].rotate_right(14) ^ s[4].rotate_right(18) ^ s[4].rotate_right(41);
            let ch = (s[4] & s[5]) ^ ((!s[4]) & s[6]);
            let wolf_ch = (s[4] >> 3) ^ ch;
            let temp1 = s[7]
                .wrapping_add(big_s1)
                .wrapping_add(wolf_ch)
                .wrapping_add(SHA512_K[j])
                .wrapping_add(w[j]);

            let big_s0 = s[0].rotate_right(28) ^ s[0].rotate_right(34) ^ s[0].rotate_right(39);
            let maj = (s[0] & s[1]) ^ (s[0] & s[2]) ^ (s[1] & s[2]);
            let temp2 = big_s0.wrapping_add(maj);

            s[7] = s[6];
            s[6] = s[5];
            s[5] = s[4];
            s[4] = s[3].wrapping_add(temp1);
            s[3] = s[2];
            s[2] = s[1];
            s[1] = s[0];
            s[0] = temp1.wrapping_add(temp2);
        }

        for i in 0..8 {
            h[i] = h[i].wrapping_add(s[i] ^ 0x1234_5678_9ABC_DEF0);
        }
    }

    let mut out = [0u8; 128];
    for (idx, &word) in h.iter().enumerate() {
        for nib in 0..16 {
            let shift = (15 - nib) * 4;
            out[idx * 16 + nib] = HEX[((word >> shift) & 0xF) as usize];
        }
    }
    out
}
