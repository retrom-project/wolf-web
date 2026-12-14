//! Custom WOLF AES-128-CTR (`WolfAes.hpp`) and WolfChaCha20 (`WolfChaCha20.hpp`) ciphers
//! (UberWolfLib MIT).

use super::is_wolf_v35;

// ---------------------------------------------------------------------------
// WolfAes: Custom AES-128-CTR (modified key schedule) with O(1) CTR seek
// ---------------------------------------------------------------------------

const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            r ^= a;
        }
        a = (a << 1) ^ if (a & 0x80) != 0 { 0x1B } else { 0 };
        b >>= 1;
        i += 1;
    }
    r
}

const fn build_aes_sbox() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut inv = 1u8;
        let mut j = 0;
        while j < 254 {
            inv = gf_mul(inv, i as u8);
            j += 1;
        }
        table[i] = inv
            ^ inv.rotate_left(1)
            ^ inv.rotate_left(2)
            ^ inv.rotate_left(3)
            ^ inv.rotate_left(4)
            ^ 0x63;
        i += 1;
    }
    table
}

const AES_SBOX: [u8; 256] = build_aes_sbox();
const AES_RCON: [u8; 11] = [
    0x8D, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36,
];

/// Custom WOLF AES-128-CTR cipher (non-standard `keyExpansion` per `WolfAes.hpp`).
#[derive(Debug, Clone)]
pub struct WolfAes {
    round_keys: [u8; 176],
    iv: [u8; 16],
}

impl WolfAes {
    /// Constructs a `WolfAes` from raw 16-byte key and 16-byte IV using Wolf's modified key schedule.
    pub fn from_key_iv(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        let mut rk = [0u8; 176];
        rk[..16].copy_from_slice(key);
        for i in 4..44usize {
            let k = (i - 1) * 4;
            let mut t = [rk[k], rk[k + 1], rk[k + 2], rk[k + 3]];
            if (i % 4) == 0 {
                t.rotate_left(1);
                // WolfRPG modified SubWord
                t = [
                    AES_SBOX[usize::from(t[0])] ^ AES_RCON[i / 4],
                    AES_SBOX[usize::from(t[1])] >> 4,
                    !AES_SBOX[usize::from(t[2])],
                    AES_SBOX[usize::from(t[3])].rotate_right(7),
                ];
            }
            let dst = i * 4;
            let prev = (i - 4) * 4;
            rk[dst] = rk[prev] ^ t[0];
            rk[dst + 1] = rk[prev + 1] ^ t[1];
            rk[dst + 2] = rk[prev + 2] ^ t[2];
            rk[dst + 3] = rk[prev + 3] ^ t[3];
        }
        Self {
            round_keys: rk,
            iv: *iv,
        }
    }

    /// Derives the DXA v8 AES-128-CTR key and IV from header `p15`, optional 4-byte `pro_key`,
    /// and `crypt_version`.
    pub fn from_archive_header(
        p15: &[u8; 15],
        pro_key: Option<&[u8; 4]>,
        crypt_version: u16,
    ) -> Self {
        let pk = pro_key.copied().unwrap_or([0u8; 4]);
        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];

        if is_wolf_v35(crypt_version) {
            for i in 0..15usize {
                let pk_i = pk[i & 3];
                let pk_i1 = pk[(i + 1) & 3];
                let pk_i2 = pk[(i + 2) & 3];
                let idx_k = ((i * (usize::from(pk_i % 5) + 7)) ^ (3 * usize::from(p15[i]))) % 15;
                let idx_iv = ((i * (usize::from(pk_i1 % 7) + 11))
                    ^ (5 * usize::from(p15[(i + 3) % 15])))
                    % 15;

                key[i] ^=
                    (((i ^ usize::from(pk_i)) + (usize::from(p15[idx_k]) << (i % 3))) % 0xFB) as u8;
                iv[i] ^= ((usize::from(p15[idx_iv] >> (i % 2)) + ((i * i) ^ usize::from(pk_i2)))
                    % 0xF6) as u8;

                key[15] ^=
                    ((7 * (usize::from(p15[i]) + ((i + 1) ^ usize::from(pk_i)))) % 0xFD) as u8;
                let diff = u16::from(p15[i]).wrapping_sub(u16::from(((i * 2) as u8) ^ pk_i2));
                iv[15] ^= 11u16.wrapping_mul(diff) as u8;
            }
        } else if crypt_version == 0x3F2 {
            for i in 0..15usize {
                let pk_i = pk[i & 3];
                let pk_i2 = pk[(i + 2) & 3];
                let i8 = i as u8;
                key[i] ^= p15[(i * 7) % 15]
                    .wrapping_add(pk_i)
                    .wrapping_mul(i8)
                    .wrapping_mul(i8);
                iv[i] ^= p15[(i * 11) % 15]
                    .wrapping_add(pk_i2)
                    .wrapping_sub(i8.wrapping_mul(i8));
                key[15] ^= i8.wrapping_mul(3).wrapping_add(p15[i]).wrapping_add(pk_i);
                iv[15] ^= i8.wrapping_mul(5).wrapping_add(p15[i]).wrapping_add(pk_i2);
            }
        } else {
            for i in 0..15usize {
                let i8 = i as u8;
                key[i] ^= p15[(i * 7) % 15].wrapping_add(i8.wrapping_mul(i8));
                iv[i] ^= p15[(i * 11) % 15].wrapping_sub(i8.wrapping_mul(i8));
                key[15] ^= p15[i].wrapping_add(i8.wrapping_mul(3));
                iv[15] ^= p15[i].wrapping_add(i8.wrapping_mul(5));
            }
        }

        key[0] ^= pk[0];
        iv[10] ^= pk[0];
        key[4] ^= pk[1];
        iv[1] ^= pk[1];
        key[8] ^= pk[2];
        iv[4] ^= pk[2];
        key[12] ^= pk[3];
        iv[7] ^= pk[3];

        Self::from_key_iv(&key, &iv)
    }

    fn encrypt_block(&self, counter: [u8; 16]) -> [u8; 16] {
        let mut s = counter;
        for (i, b) in s.iter_mut().enumerate() {
            *b ^= self.round_keys[i];
        }
        for round in 1..=10usize {
            for b in &mut s {
                *b = AES_SBOX[usize::from(*b)];
            }
            // ShiftRows (column-major state)
            let t = s;
            for col in 0..4 {
                for row in 0..4 {
                    s[4 * col + row] = t[4 * ((col + row) % 4) + row];
                }
            }
            if round != 10 {
                // MixColumns
                for col in s.as_chunks_mut::<4>().0 {
                    let a = [col[0], col[1], col[2], col[3]];
                    let all = a[0] ^ a[1] ^ a[2] ^ a[3];
                    for i in 0..4 {
                        col[i] ^= all ^ gf_mul(a[i] ^ a[(i + 1) % 4], 2);
                    }
                }
            }
            let rk_off = round * 16;
            for (i, b) in s.iter_mut().enumerate() {
                *b ^= self.round_keys[rk_off + i];
            }
        }
        s
    }

    /// Advances the 128-bit big-endian CTR counter by `blocks` blocks in O(1).
    pub fn seek_blocks(&mut self, blocks: u64) {
        let val = u128::from_be_bytes(self.iv).wrapping_add(u128::from(blocks));
        self.iv = val.to_be_bytes();
    }

    /// Processes a contiguous region starting at a fresh 16-byte CTR block.
    /// The counter advances by `ceil(data.len() / 16)` blocks (discarding unused trailing
    /// keystream bytes, matching `WolfAes::aesCtrXCrypt`).
    pub fn crypt_region(&mut self, data: &mut [u8]) {
        for chunk in data.chunks_mut(16) {
            let keystream = self.encrypt_block(self.iv);
            self.seek_blocks(1);
            for (b, k) in chunk.iter_mut().zip(keystream) {
                *b ^= k;
            }
        }
    }

    /// Random-access CTR encryption/decryption of a sub-slice at `byte_offset` within a
    /// single AES-CTR region, without mutating `self`.
    pub fn crypt_at_byte_offset(&self, byte_offset: u64, mut data: &mut [u8]) {
        if data.is_empty() {
            return;
        }
        let mut cursor = self.clone();
        cursor.seek_blocks(byte_offset / 16);
        let intra = (byte_offset % 16) as usize;
        if intra != 0 {
            let keystream = cursor.encrypt_block(cursor.iv);
            cursor.seek_blocks(1);
            let n = (16 - intra).min(data.len());
            for (b, &k) in data[..n].iter_mut().zip(&keystream[intra..intra + n]) {
                *b ^= k;
            }
            data = &mut data[n..];
        }
        cursor.crypt_region(data);
    }
}

// ---------------------------------------------------------------------------
// WolfChaCha20 (UberWolfLib MIT WolfChaCha20.hpp)
// ---------------------------------------------------------------------------

#[inline]
fn chacha_quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

/// Applies WolfChaCha20 stream cipher starting at byte offset `start_pos`.
pub fn wolf_chacha20_xor(key: &[u8; 32], nonce: &[u8; 12], start_pos: u64, data: &mut [u8]) {
    const CONSTANTS: &[u8; 16] = b"expand 32-byte k";
    let mut state = [0u32; 16];
    for (slot, chunk) in state[0..4].iter_mut().zip(CONSTANTS.as_chunks::<4>().0) {
        *slot = u32::from_le_bytes(*chunk);
    }
    for (slot, chunk) in state[4..12].iter_mut().zip(key.as_chunks::<4>().0) {
        *slot = u32::from_le_bytes(*chunk);
    }
    let nonce_words = nonce.as_chunks::<4>().0;
    let initial_block = 1u64.wrapping_add(start_pos / 64);
    state[12] = initial_block as u32;
    state[13] = u32::from_le_bytes(nonce_words[0]).wrapping_add((initial_block >> 32) as u32);
    state[14] = u32::from_le_bytes(nonce_words[1]);
    state[15] = u32::from_le_bytes(nonce_words[2]);

    let mut pos = 0usize;
    let mut intra = (start_pos % 64) as usize;

    while pos < data.len() {
        let mut ws = state;
        for _ in 0..10 {
            chacha_quarter_round(&mut ws, 0, 4, 8, 12);
            chacha_quarter_round(&mut ws, 1, 5, 9, 13);
            chacha_quarter_round(&mut ws, 2, 6, 10, 14);
            chacha_quarter_round(&mut ws, 3, 7, 11, 15);
            chacha_quarter_round(&mut ws, 0, 5, 10, 15);
            chacha_quarter_round(&mut ws, 1, 6, 11, 12);
            chacha_quarter_round(&mut ws, 2, 7, 8, 13);
            chacha_quarter_round(&mut ws, 3, 4, 9, 14);
        }
        let mut ks = [0u8; 64];
        for i in 0..16 {
            let word = ws[i].wrapping_add(state[i]);
            ks[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        state[12] = state[12].wrapping_add(1);
        if state[12] == 0 {
            state[13] = state[13].wrapping_add(1);
        }

        let n = (64 - intra).min(data.len() - pos);
        for i in 0..n {
            data[pos + i] ^= ks[intra + i];
        }
        pos += n;
        intra = 0;
    }
}
