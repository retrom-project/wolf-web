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

    if mode == 0x00 {
        // Native WOLF 2.x `Game.exe` (`0x41ce9e..0x41d0b5`): 1-byte additive checksum over
        // decrypted payload bytes `[20..]` stored in `header[2]`.
        let actual = payload.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        if actual != raw[2] {
            return None;
        }
    } else if (1..=199).contains(&mode) {
        let expected = (u16::from(raw[4]) << 8) | u16::from(raw[7]);
        let xor_all = payload.iter().fold(0u8, |acc, &b| acc ^ b);
        let actual = compute_sav_checksum(xor_all, raw[9]);
        if actual != expected {
            return None;
        }
    }

    Some((is_utf8, payload))
}

fn push_lz4_ext_len(out: &mut Vec<u8>, mut rem: usize) {
    while rem >= 255 {
        out.push(255);
        rem -= 255;
    }
    out.push(rem as u8);
}

/// Clean-room MPL-2.0 raw LZ4 block compressor compatible with `LZ4_decompress_safe` (WOLF 3.31+
/// `.sav` modes `0x02`/`0x03`) and [`wolf_data::decode_block`].
///
/// Enforces the LZ4 end-of-block rule (last 5 bytes are always literals, max 65,535-byte
/// backreference offset, minimum 4-byte match length) and supports overlapping RLE matches.
pub(crate) fn encode_lz4_block(input: &[u8]) -> Vec<u8> {
    const HASH_BITS: usize = 12;
    const HASH_SIZE: usize = 1 << HASH_BITS;

    if input.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(input.len() / 2 + 16);
    if input.len() < 13 {
        let token = (input.len().min(15) as u8) << 4;
        out.push(token);
        if input.len() >= 15 {
            push_lz4_ext_len(&mut out, input.len() - 15);
        }
        out.extend_from_slice(input);
        return out;
    }

    let mut table = [u32::MAX; HASH_SIZE];
    let mf_limit = input.len() - 12;
    let match_limit = input.len() - 5;

    let mut anchor = 0usize;
    let mut ip = 0usize;
    while ip < mf_limit {
        let seq = u32::from_le_bytes([input[ip], input[ip + 1], input[ip + 2], input[ip + 3]]);
        let hash = (seq.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize;
        let cand_raw = table[hash];
        table[hash] = ip as u32;

        if cand_raw != u32::MAX {
            let cand = cand_raw as usize;
            let offset = ip - cand;
            if (1..=65_535).contains(&offset) && input[cand..cand + 4] == input[ip..ip + 4] {
                let mut match_len = 4usize;
                while ip + match_len < match_limit
                    && input[cand + match_len] == input[ip + match_len]
                {
                    match_len += 1;
                }

                let lit_len = ip - anchor;
                let ml_extra = match_len - 4;
                let token = ((lit_len.min(15) as u8) << 4) | (ml_extra.min(15) as u8);
                out.push(token);
                if lit_len >= 15 {
                    push_lz4_ext_len(&mut out, lit_len - 15);
                }
                out.extend_from_slice(&input[anchor..ip]);
                out.extend_from_slice(&(offset as u16).to_le_bytes());
                if ml_extra >= 15 {
                    push_lz4_ext_len(&mut out, ml_extra - 15);
                }

                ip += match_len;
                anchor = ip;
                if ip >= 2 && ip < mf_limit {
                    let prev = ip - 2;
                    let prev_seq = u32::from_le_bytes([
                        input[prev],
                        input[prev + 1],
                        input[prev + 2],
                        input[prev + 3],
                    ]);
                    let prev_h =
                        (prev_seq.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize;
                    table[prev_h] = prev as u32;
                }
                continue;
            }
        }
        ip += 1 + ((ip - anchor) >> 6);
    }

    // Final literal-only LZ4 sequence.
    let lit_len = input.len() - anchor;
    let token = (lit_len.min(15) as u8) << 4;
    out.push(token);
    if lit_len >= 15 {
        push_lz4_ext_len(&mut out, lit_len - 15);
    }
    out.extend_from_slice(&input[anchor..]);
    out
}

/// Encrypts, compresses (modes `0x02`/`0x03`), and attaches the exact 20-byte WOLF header +
/// checksum (`sub_998350`) to a framed `0x19..0x19` native `.sav` payload (`GamePro.exe` `0x9bb0c0`).
///
/// Supported `mode` values:
/// - `0x00`: WOLF 2.x 3-seed MSVC LCG XOR stream (`raw[0]` step 1, `raw[3]` step 2, `raw[9]` step 5).
/// - `0x01`: WOLF 3.x MT19937 128-byte XOR stream without compression.
/// - `0x02`: WOLF 3.31+ LZ4 block + MT19937 128-byte XOR stream.
/// - `0x03`: WOLF 3.5+ LZ4 block + MT19937 128-byte XOR stream + 20-byte block swap (`raw[11]`, `raw[14]`).
pub fn encrypt_native_sav(
    payload: &[u8],
    mode: u8,
    is_utf8: bool,
    header_seed: [u8; 20],
) -> Option<Vec<u8>> {
    if mode > 0x03
        || payload.len() < 5
        || payload.len() > MAX_SAV_DECOMPRESSED_BYTES
        || payload[0] != SAV_MARKER
        || *payload.last()? != SAV_MARKER
    {
        return None;
    }

    let mut header = header_seed;
    header[6] = if is_utf8 { 0x55 } else { 0x00 };
    header[8] = mode;

    if mode == 0x00 {
        // Native WOLF 2.x `Game.exe` (`0x41ce9e..0x41d0b5`) validates `header[2] == sum(payload) & 0xFF`.
        header[2] = payload.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        let mut buf = Vec::with_capacity(20 + payload.len());
        buf.extend_from_slice(&header);
        buf.extend_from_slice(payload);
        let seeds = [
            (header[0], 1usize),
            (header[3], 2usize),
            (header[9], 5usize),
        ];
        for (seed, step) in seeds {
            let mut rng = MsvcRng::new(u32::from(seed));
            let mut j = 20usize;
            while j < buf.len() {
                buf[j] ^= (rng.next_u15() >> 12) as u8;
                j += step;
            }
        }
        return Some(buf);
    }

    // Modes 0x01..=0x03: ensure non-zero MT19937 seed bytes and compute `sub_998350` checksum
    // over the uncompressed payload bytes `[20..]` before LZ4 compression & encryption.
    if header[0] == 0 && header[1] == 0 && header[5] == 0 {
        header[0] = 0x12;
        header[1] = 0x34;
        header[5] = 0x56;
    }
    let xor_all = payload.iter().fold(0u8, |acc, &b| acc ^ b);
    let cksum = compute_sav_checksum(xor_all, header[9]);
    header[4] = (cksum >> 8) as u8;
    header[7] = (cksum & 0xFF) as u8;

    let mut buf = if mode == 0x01 {
        let mut v = Vec::with_capacity(20 + payload.len());
        v.extend_from_slice(&header);
        v.extend_from_slice(payload);
        v
    } else {
        let comp = encode_lz4_block(payload);
        let mut v = Vec::with_capacity(28 + comp.len());
        v.extend_from_slice(&header);
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        v.extend_from_slice(&comp);
        v
    };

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

    if mode == 0x03 {
        let a = 20usize + usize::from(buf[11] % 30);
        let b = 80usize + usize::from(buf[14] % 40);
        if b + 20 <= buf.len() {
            let (left, right) = buf.split_at_mut(b);
            left[a..a + 20].swap_with_slice(&mut right[..20]);
        }
    }

    Some(buf)
}
