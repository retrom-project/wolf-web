//! Native WOLF `.sav` binary decryption (modes `0x00`..`0x03`), LZ4 inflation, and checksum.

use super::SAV_MARKER;
use wolf_data::decode_block;

const MAX_SAV_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct MsvcRng {
    state: u32,
}

impl MsvcRng {
    pub(super) const fn new(seed: u32) -> Self {
        Self { state: seed }
    }

    pub(super) fn next_u15(&mut self) -> u32 {
        self.state = self.state.wrapping_mul(214_013).wrapping_add(2_531_011);
        (self.state >> 16) & 0x7FFF
    }
}

pub(super) struct Mt19937 {
    mt: [u32; 624],
    index: usize,
}

impl Mt19937 {
    pub(super) fn new(seed: u32) -> Self {
        let mut mt = [0u32; 624];
        mt[0] = seed;
        for i in 1..624 {
            let prev = mt[i - 1];
            mt[i] = 1_812_433_253u32
                .wrapping_mul(prev ^ (prev >> 30))
                .wrapping_add(i as u32);
        }
        Self { mt, index: 624 }
    }

    fn twist(&mut self) {
        for i in 0..624 {
            let x = (self.mt[i] & 0x8000_0000) | (self.mt[(i + 1) % 624] & 0x7FFF_FFFF);
            let mut xa = x >> 1;
            if (x & 1) != 0 {
                xa ^= 0x9908_B0DF;
            }
            self.mt[i] = self.mt[(i + 397) % 624] ^ xa;
        }
        self.index = 0;
    }

    pub(super) fn next_u32(&mut self) -> u32 {
        if self.index >= 624 {
            self.twist();
        }
        let mut y = self.mt[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9D2C_5680;
        y ^= (y << 15) & 0xEFC6_0000;
        y ^= y >> 18;
        y
    }
}

/// Computes the WOLF 3.x `.sav` header checksum (`sub_998350`, verified whenever `1 <= mode <= 199`).
pub(crate) fn compute_sav_checksum(xor_all: u8, s: u8) -> u16 {
    let x = u32::from(xor_all);
    let s32 = u32::from(s);
    match s % 3 {
        0 => (7u32.wrapping_mul(x ^ s32).wrapping_add(17) & 0xFFFF) as u16,
        1 => {
            // Native `sub_998350`: `s << 4` is intentionally NOT masked to u8.
            let rot = (s32 << 4) | (s32 >> 4);
            (s32.wrapping_add(x ^ rot ^ 0x55) & 0xFFFF) as u16
        }
        _ => {
            let inv = (x ^ !s32) & 0xFFFF;
            let mul = 3u32.wrapping_mul(inv.wrapping_add(51)) & 0xFFFF;
            ((s32 ^ mul) & 0xFFFF) as u16
        }
    }
}

/// Decrypts, decompresses (LZ4 for modes `0x02`/`0x03`), and verifies the header checksum of a
/// native WOLF 2.x/3.x `.sav` file.
///
/// Returns `Some((is_utf8, payload))` when the file decrypts and passes checksum + `0x19..0x19`
/// framing checks; returns `None` otherwise (including for `WLFWEB01` JSON/zlib envelopes).
pub fn decrypt_native_sav(raw: &[u8]) -> Option<(bool, Vec<u8>)> {
    if raw.len() < 21 || raw.starts_with(b"WLFWEB01") {
        return None;
    }
    let is_utf8 = raw[6] == 0x55;
    let mode = raw[8];
    let mut buf = raw.to_vec();

    let payload = match mode {
        0x00 => {
            let seeds = [(raw[0], 1usize), (raw[3], 2usize), (raw[9], 5usize)];
            for (seed, step) in seeds {
                let mut rng = MsvcRng::new(u32::from(seed));
                let mut j = 20usize;
                while j < buf.len() {
                    buf[j] ^= (rng.next_u15() >> 12) as u8;
                    j += step;
                }
            }
            buf[20..].to_vec()
        }
        0x01..=0x03 => {
            if mode == 0x03 {
                let a = 20usize + usize::from(buf[11] % 30);
                let b = 80usize + usize::from(buf[14] % 40);
                if b + 20 <= buf.len() {
                    let (left, right) = buf.split_at_mut(b);
                    left[a..a + 20].swap_with_slice(&mut right[..20]);
                }
            }
            let x = (u32::from(buf[0]) << 16) | (u32::from(buf[1]) << 8) | u32::from(buf[5]);
            let y = (x << 13) ^ x;
            let z = (y >> 17) ^ y;
            let mt_seed = (z << 5) ^ z;
            let mut mt = Mt19937::new(mt_seed);
            let mut key = [0u8; 128];
            for slot in &mut key {
                *slot = (mt.next_u32() & 0xFF) as u8;
            }
            for (i, byte) in buf.iter_mut().enumerate().skip(20) {
                *byte ^= key[i % 128];
            }
            if mode == 0x01 {
                buf[20..].to_vec()
            } else {
                if buf.len() < 28 {
                    return None;
                }
                let uncomp_sz = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]) as usize;
                let comp_sz = u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]) as usize;
                let end = 28usize.checked_add(comp_sz)?;
                if end > buf.len() || uncomp_sz > MAX_SAV_DECOMPRESSED_BYTES {
                    return None;
                }
                decode_block(&buf[28..end], uncomp_sz, MAX_SAV_DECOMPRESSED_BYTES).ok()?
            }
        }
        _ => return None,
    };

    if payload.len() < 5 || payload[0] != SAV_MARKER || *payload.last()? != SAV_MARKER {
        return None;
    }

    if (1..=199).contains(&mode) {
        let expected = (u16::from(raw[4]) << 8) | u16::from(raw[7]);
        let xor_all = payload.iter().fold(0u8, |acc, &b| acc ^ b);
        let actual = compute_sav_checksum(xor_all, raw[9]);
        if actual != expected {
            return None;
        }
    }

    Some((is_utf8, payload))
}
