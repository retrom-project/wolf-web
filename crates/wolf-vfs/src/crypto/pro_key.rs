//! WOLF Pro RNG primitives (`Mt19937`, `WolfProRngData`) and DXArchive key derivation
//! from `GameFile.wolf` / legacy `GameFile.data` (UberWolfLib MIT).

use super::{MsvcRng, WolfAes};
use crate::error::{Result, VfsError};

// ---------------------------------------------------------------------------
// MT19937 & WolfRng chain (shared with WOLF Pro v3.3 BasicData decryption)
// ---------------------------------------------------------------------------

pub(super) struct Mt19937 {
    mt: [u32; 624],
    index: usize,
}

impl Mt19937 {
    pub(super) fn new(seed: u32) -> Self {
        let mut mt = [0u32; 624];
        mt[0] = seed;
        for i in 1..624usize {
            mt[i] = 1_812_433_253u32
                .wrapping_mul(mt[i - 1] ^ (mt[i - 1] >> 30))
                .wrapping_add(i as u32);
        }
        Self { mt, index: 624 }
    }

    fn twist(&mut self) {
        for i in 0..624usize {
            let x = (self.mt[i] & 0x8000_0000) + (self.mt[(i + 1) % 624] & 0x7FFF_FFFF);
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

pub(super) struct WolfProRngData {
    seed1: u32,
    seed2: u32,
    counter: u32,
    data: Box<[[u32; 256]; 32]>,
}

impl WolfProRngData {
    pub(super) fn new() -> Self {
        Self {
            seed1: 0,
            seed2: 0,
            counter: 0,
            data: Box::new([[0u32; 256]; 32]),
        }
    }

    fn custom_rng1(&mut self) -> u32 {
        let seed1 = self.seed1;
        let seed_p1 = seed1 ^ (((seed1 << 11) ^ seed1) >> 8);
        let seed = (seed1 << 11) ^ seed_p1;
        let mut state = 1_664_525u32.wrapping_mul(seed).wrapping_add(1_013_904_223);
        let state_mod = if (13u32.wrapping_mul(seed_p1).wrapping_add(95) & 1) == 0 {
            state / 8
        } else {
            state.wrapping_mul(4)
        };
        state ^= state_mod;
        let state_mod2 = if (state & 0x400) != 0 {
            state ^= state << 21;
            state >> 9
        } else {
            state ^= state.wrapping_mul(4);
            state >> 22
        };
        state ^= state_mod2;
        if state.trailing_zeros() >= 20 {
            state = state.wrapping_add(256);
        }
        self.seed1 = state;
        state
    }

    fn custom_rng2(&mut self) -> u32 {
        let seed = self.seed1;
        let mut state = 1_664_525u32.wrapping_mul(seed).wrapping_add(1_013_904_223);
        let shift = (seed & 7) + 1;
        match state % 3 {
            0 => state ^= state << shift,
            1 => state ^= state >> shift,
            _ => state = (!state).wrapping_add(state << shift),
        }
        if state != 0 {
            if (state as u16) == 0 {
                state ^= 0x55AA_55AA;
            }
        } else {
            state = 0x17_3BEF;
        }
        self.seed1 = state;
        state
    }

    fn custom_rng3(&mut self) -> u32 {
        let seed = self.seed2;
        let mut state = 1_566_083_941u32.wrapping_mul(seed) ^ 292_331_520u32.wrapping_mul(seed);
        state ^= (state >> 17) ^ 32u32.wrapping_mul(state ^ (state >> 17));
        state = 69_069u32.wrapping_mul(state ^ ((state ^ (state >> 11)) & 0x3FFF_FFFF));
        if state != 0 {
            if (state as u16) == 0 {
                state ^= 0x59A6_F141;
            }
            if state.trailing_zeros() >= 20 {
                state = state.wrapping_add(256);
            }
        } else {
            state = 1_566_083_941;
        }
        self.seed2 = state;
        state
    }

    fn fill_chain(&mut self, outer_idx: usize) {
        for i in 0..256usize {
            let rn = self.custom_rng2();
            let mut d = rn ^ self.custom_rng3();
            self.counter = self.counter.wrapping_add(1);
            let c = self.counter;
            if (c & 1) == 0 {
                d = d.wrapping_add(self.custom_rng3());
            }
            if c.is_multiple_of(3) {
                d ^= self.custom_rng1().wrapping_add(3);
            }
            if c.is_multiple_of(7) {
                d = d.wrapping_add(self.custom_rng3().wrapping_add(1));
            }
            if c.trailing_zeros() >= 3 {
                d = d.wrapping_mul(self.custom_rng1());
            }
            if (i as u32).wrapping_add(self.seed1).is_multiple_of(5) {
                d ^= self.custom_rng1();
            }
            if c.is_multiple_of(9) {
                d = d.wrapping_add(self.custom_rng2().wrapping_add(4));
            }
            if c.is_multiple_of(0x18) {
                d = d.wrapping_add(self.custom_rng2().wrapping_add(7));
            }
            if c.is_multiple_of(0x1F) {
                d = d.wrapping_add(3u32.wrapping_mul(self.custom_rng3()));
            }
            if c.is_multiple_of(0x3D) {
                d = d.wrapping_add(self.custom_rng3().wrapping_add(1));
            }
            if c.is_multiple_of(0xA1) {
                d = d.wrapping_add(self.custom_rng2());
            }
            if (rn as u16) == 256 {
                d = d.wrapping_add(3u32.wrapping_mul(self.custom_rng3()));
            }
            self.data[outer_idx][i] = d;
        }
    }

    pub(super) fn run_rng_chain(&mut self, seed1: u32, seed2: u32) {
        self.seed1 = seed1;
        self.seed2 = seed2;
        self.counter = 0;
        for outer in 0..32 {
            self.fill_chain(outer);
        }
    }

    fn mix_byte(&mut self, mut a2: u32, mut a3: u32, idx: usize, out: &mut [u8; 48]) {
        let mut iters = 20u32;
        let mut i = 0u32;
        while i < iters {
            let idx1 = ((a2 ^ self.custom_rng1()) & 0x1F) as usize;
            let idx2 = ((a3 ^ self.custom_rng2()) & 0xFF) as usize;
            a3 = self.data[idx1][idx2];
            match a2.wrapping_add(self.counter) % 0x14 {
                1 => self.fill_chain((a2.wrapping_add(5) & 0x1F) as usize),
                2 => a3 ^= self.custom_rng1(),
                5 if a2.trailing_zeros() >= 20 => {
                    out[idx] ^= self.custom_rng3() as u8;
                }
                9 | 0x0E => {
                    let target = (self.custom_rng2() % 0x30) as usize;
                    out[target] = out[target].wrapping_add(a3 as u8);
                }
                0x0B => out[idx] ^= self.custom_rng1() as u8,
                0x11 => iters = iters.saturating_add(1),
                0x13 if (a2 as u16) == 0 => {
                    out[idx] ^= self.custom_rng2() as u8;
                }
                _ => {}
            }
            a2 = a2.wrapping_add(self.custom_rng3());
            if iters > 50 {
                iters = 50;
            }
            i += 1;
        }
        out[idx] = out[idx].wrapping_add(a3 as u8);
    }

    pub(super) fn aes_key_gen(&mut self, seed_bytes: [u8; 4]) -> ([u8; 16], [u8; 16]) {
        self.run_rng_chain(u32::from(seed_bytes[0]), u32::from(seed_bytes[1]));
        let mut crypt_data = [0u8; 48];
        for i in 0..48u32 {
            self.mix_byte(
                i.wrapping_add(u32::from(seed_bytes[3])),
                u32::from(seed_bytes[2]).wrapping_sub(i),
                i as usize,
                &mut crypt_data,
            );
        }

        let mut indexes: [u8; 48] = std::array::from_fn(|i| i as u8);
        let mut rng = MsvcRng::new(u32::from(seed_bytes[1] ^ seed_bytes[2]));
        for i in 0..48usize {
            let swap_idx = (usize::from(rng.next_u15())) % 48;
            indexes.swap(i, swap_idx);
        }
        let mut res = [0u8; 48];
        for i in 0..48 {
            res[i] = crypt_data[usize::from(indexes[i])];
        }
        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];
        key.copy_from_slice(&res[0..16]);
        iv.copy_from_slice(&res[16..32]);
        (key, iv)
    }
}

// ---------------------------------------------------------------------------
// WOLF Pro DXArchive key derivation from `GameFile.wolf` (UberWolfLib MIT)
// ---------------------------------------------------------------------------

/// Derived DXArchive encryption credentials extracted from a WOLF Pro `GameFile.wolf` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProDxArcKey {
    /// WOLF Pro v1 (`bytes[0] == 0xA0`, `crypt_version == 1000`): DXA v8 key string.
    V1KeyString(Vec<u8>),
    /// WOLF Pro v2 / v3.3x / v3.5x (e.g. `bytes[0] == 0xA2`, `crypt_version == 1010` / `1020`):
    /// DXA v8 WolfCrypt outer salt key string plus 4-byte `pro_key`.
    V2WolfCrypt {
        key_string: Vec<u8>,
        pro_key: [u8; 4],
    },
    /// WOLF Pro ChaCha20 (`bytes[0] == 0xF1`, `crypt_version == 0xC8`):
    /// 32-byte ChaCha20 key and 12-byte nonce.
    ChaCha20 { key: [u8; 32], nonce: [u8; 12] },
}

fn derive_legacy_gamefile_data_key(gamefile_bytes: &[u8]) -> Result<ProDxArcKey> {
    const SEED_OFFSET: usize = 4;
    const KEY_LEN_OFFSET: usize = 9;
    const XOR_START_OFFSET: usize = 10;
    const KEY_START_OFFSET: usize = 20;
    const PAYLOAD_LEN: usize = 17_705;
    const SENTINEL_OFFSET: usize = KEY_START_OFFSET + PAYLOAD_LEN;
    const TOTAL_LEN: usize = SENTINEL_OFFSET + 1;
    const STEP_DIVISOR: usize = PAYLOAD_LEN - 1_000;
    const SENTINEL_BYTE: u8 = 0x91;

    if gamefile_bytes.len() < TOTAL_LEN {
        return Err(VfsError::Decryption(format!(
            "legacy GameFile.data too short ({} < {TOTAL_LEN})",
            gamefile_bytes.len()
        )));
    }
    if gamefile_bytes[SENTINEL_OFFSET] != SENTINEL_BYTE {
        return Err(VfsError::Decryption(format!(
            "legacy GameFile.data invalid sentinel 0x{:02x} (expected 0x{SENTINEL_BYTE:02x})",
            gamefile_bytes[SENTINEL_OFFSET]
        )));
    }
    let mut buf = gamefile_bytes[..TOTAL_LEN].to_vec();
    let mut rng = MsvcRng::new(u32::from(buf[SEED_OFFSET]));
    for byte in &mut buf[XOR_START_OFFSET..SENTINEL_OFFSET] {
        *byte ^= (rng.next_u15() >> 12) as u8;
    }
    let key_len = usize::from(buf[KEY_LEN_OFFSET]);
    if key_len == 0 {
        return Err(VfsError::Decryption(
            "legacy GameFile.data declares zero key length".into(),
        ));
    }
    let step = STEP_DIVISOR / key_len;
    let mut key = Vec::with_capacity(key_len);
    for i in 0..key_len {
        let offset = KEY_START_OFFSET.saturating_add(i.saturating_mul(step));
        let b = *buf.get(offset).ok_or_else(|| {
            VfsError::Decryption(format!(
                "legacy GameFile.data key offset {offset} out of bounds ({})",
                buf.len()
            ))
        })?;
        if b == 0 {
            break;
        }
        key.push(b);
    }
    if key.is_empty() {
        return Err(VfsError::Decryption(
            "legacy GameFile.data produced empty key".into(),
        ));
    }
    Ok(ProDxArcKey::V1KeyString(key))
}

fn derive_pro_v1_key(gamefile_bytes: &[u8]) -> Result<ProDxArcKey> {
    const MIN_FILESIZE: usize = 0x5CB8;
    const SEED_OFFSET: usize = 4;
    const KEY_LEN_OFFSET: usize = 19;
    const XOR_START_OFFSET: usize = 20;
    const KEY_START_OFFSET: usize = 30;
    const STEP_DIVISOR: usize = 0x58B1;

    if gamefile_bytes.len() < MIN_FILESIZE {
        return Err(VfsError::Decryption(format!(
            "Pro v1 GameFile.wolf too short ({} < {MIN_FILESIZE})",
            gamefile_bytes.len()
        )));
    }
    let mut buf = gamefile_bytes.to_vec();
    let mut rng = MsvcRng::new(u32::from(buf[SEED_OFFSET]));
    for byte in &mut buf[XOR_START_OFFSET..] {
        *byte ^= (rng.next_u15() >> 12) as u8;
    }
    let key_len = usize::from(buf[KEY_LEN_OFFSET]);
    if key_len == 0 {
        return Err(VfsError::Decryption(
            "Pro v1 GameFile.wolf declares zero key length".into(),
        ));
    }
    let step = STEP_DIVISOR / key_len;
    let mut offset = KEY_START_OFFSET;
    let mut key = Vec::with_capacity(key_len);
    for _ in 0..key_len {
        let b = *buf.get(offset).ok_or_else(|| {
            VfsError::Decryption(format!(
                "Pro v1 GameFile.wolf key offset {offset} out of bounds ({})",
                buf.len()
            ))
        })?;
        if b == 0 {
            break;
        }
        key.push(b);
        offset = offset.saturating_add(step);
    }
    Ok(ProDxArcKey::V1KeyString(key))
}

fn derive_pro_chacha20_key(gamefile_bytes: &[u8]) -> Result<ProDxArcKey> {
    const MOD1: [u8; 4] = [0x3F, 0xA7, 0xD2, 0x1C];
    const MOD2: [u8; 4] = [0xB4, 0xE1, 0x9D, 0x58];
    const MOD3: [u8; 4] = [0x6A, 0x2B, 0x4C, 0x8E];

    if gamefile_bytes.len() <= 31 {
        return Err(VfsError::Decryption(format!(
            "Pro ChaCha20 GameFile.wolf too short ({} <= 31)",
            gamefile_bytes.len()
        )));
    }
    let size = u32::try_from(gamefile_bytes.len() - 31)
        .map_err(|_| VfsError::Decryption("GameFile.wolf size exceeds u32".into()))?;
    let remainder = size % 0x064B;
    let x = size ^ 0x70;
    let sum = remainder.wrapping_add(152);
    let div4 = (size / 4).wrapping_add(1285);
    let div2 = (size / 2).wrapping_add(171);
    let data = [
        (div4 ^ div2) as u8,
        x.wrapping_add(sum) as u8,
        x.wrapping_sub(div4) as u8,
        div4.wrapping_mul(x) as u8,
    ];

    let mut raw = [0u8; 64];
    for (i, slot) in raw.iter_mut().enumerate() {
        let idx = i % 4;
        let mut temp =
            data[idx].wrapping_add(MOD2[idx]) ^ MOD1[idx].wrapping_add(17u8.wrapping_mul(i as u8));
        temp = if (i % 2) == 0 {
            temp.rotate_right(5)
        } else {
            temp.rotate_right(2)
        };
        *slot = !(temp ^ data[idx] ^ MOD3[idx]);
    }
    let mut key = [0u8; 32];
    let mut nonce = [0u8; 12];
    key.copy_from_slice(&raw[0..32]);
    nonce.copy_from_slice(&raw[32..44]);
    Ok(ProDxArcKey::ChaCha20 { key, nonce })
}

fn derive_pro_v2_key(gamefile_bytes: &[u8]) -> Result<ProDxArcKey> {
    const HEADER_SIZE: usize = 31;

    if gamefile_bytes.len() <= HEADER_SIZE {
        return Err(VfsError::Decryption(format!(
            "Pro v2 GameFile.wolf too short ({} <= {HEADER_SIZE})",
            gamefile_bytes.len()
        )));
    }
    let data_size_usize = gamefile_bytes.len() - HEADER_SIZE;
    let data_size = u32::try_from(data_size_usize)
        .map_err(|_| VfsError::Decryption("GameFile.wolf size exceeds u32".into()))?;
    let size_div = data_size / 3;
    let val1 = size_div.wrapping_add(71).wrapping_add(size_div >> 31);
    let val2 = data_size ^ 0x70;
    let val3 = (data_size % 1200).wrapping_add(152);
    let val4 = data_size
        .wrapping_add(2u32.wrapping_mul(data_size))
        .wrapping_add(85);

    let pro_key = [
        (val4 ^ val1) as u8,
        val3.wrapping_add(val2) as u8,
        val2.wrapping_sub(val4) as u8,
        val2.wrapping_mul(val4) as u8,
    ];
    let seed_bytes = [
        val1.wrapping_add(u32::from(gamefile_bytes[3])) as u8,
        val3.wrapping_add(u32::from(gamefile_bytes[7])) as u8,
        val2.wrapping_add(u32::from(gamefile_bytes[5])) as u8,
        val4.wrapping_add(u32::from(gamefile_bytes[6])) as u8,
    ];

    let mut rd = WolfProRngData::new();
    rd.run_rng_chain(val1, val3);
    let (aes_key, aes_iv) = rd.aes_key_gen(seed_bytes);

    let mut buf = gamefile_bytes.to_vec();
    let mut aes = WolfAes::from_key_iv(&aes_key, &aes_iv);
    aes.crypt_region(&mut buf[30..30 + data_size_usize]);

    let mut k = i32::from(buf[4]) + ((i32::from(buf[3]) * i32::from(buf[6])) & 0x3FF);
    let key_len = usize::from(buf[19]);
    let data_size_i32 = i32::try_from(data_size)
        .map_err(|_| VfsError::Decryption("GameFile.wolf size exceeds i32".into()))?;

    loop {
        let mut v1 = data_size_i32;
        let mut v2 = k;
        if k != 0 {
            loop {
                let v3 = v1 % v2;
                v1 = v2;
                v2 = v3;
                if v3 == 0 {
                    break;
                }
            }
        }
        if v1 <= 1 {
            break;
        }
        k = k.wrapping_add(1);
    }

    let stride = usize::try_from(k)
        .map_err(|_| VfsError::Decryption("negative GameFile.wolf stride".into()))?;
    let base_off = 30usize + usize::from(buf[7]);
    let mut key_string = Vec::with_capacity(key_len);
    for i in 0..key_len {
        let idx = ((i.wrapping_mul(stride)) % data_size_usize) + base_off;
        let b = *buf.get(idx).ok_or_else(|| {
            VfsError::Decryption(format!(
                "Pro v2 GameFile.wolf key index {idx} out of bounds ({})",
                buf.len()
            ))
        })?;
        if b == 0 {
            break;
        }
        key_string.push(b);
    }

    Ok(ProDxArcKey::V2WolfCrypt {
        key_string,
        pro_key,
    })
}

/// Derives WOLF Pro DXArchive keys from the raw bytes of `GameFile.wolf` or legacy `GameFile.data`.
///
/// Supports:
/// - Legacy WOLF Pro `GameFile.data` (magic `E5 ED A1 9C BA 5F 9A 63`, 17,726 bytes, sentinel `0x91`)
/// - WOLF Pro v1 `GameFile.wolf` (`0xA0`, UberWolfLib MIT `WolfPro::findDxArcKeyV1`)
/// - WOLF Pro ChaCha20 `GameFile.wolf` (`0xF1`, UberWolfLib MIT `WolfDxArcKey::cc2::calcKey`)
/// - WOLF Pro v2 / v3.3x / v3.5x `GameFile.wolf` (UberWolfLib MIT `WolfDxArcKey::v2::calcKey`)
pub fn derive_pro_dxarc_key(gamefile_bytes: &[u8]) -> Result<ProDxArcKey> {
    const LEGACY_GAMEFILE_DATA_MAGIC: [u8; 8] = [0xE5, 0xED, 0xA1, 0x9C, 0xBA, 0x5F, 0x9A, 0x63];

    if gamefile_bytes.is_empty() {
        return Err(VfsError::Decryption("empty GameFile key container".into()));
    }

    // Legacy WOLF Pro v2.x `Data/GameFile.data` key container (e.g. One Way Heroics).
    if gamefile_bytes.starts_with(&LEGACY_GAMEFILE_DATA_MAGIC) {
        return derive_legacy_gamefile_data_key(gamefile_bytes);
    }

    match gamefile_bytes[0] {
        // Pro v1 (`WolfPro.cpp:findDxArcKeyV1`)
        0xA0 => derive_pro_v1_key(gamefile_bytes),
        // Pro ChaCha20 (`WolfDxArcKey.hpp:cc2::calcKey`)
        0xF1 => derive_pro_chacha20_key(gamefile_bytes),
        // Pro v2 / v3.3x / v3.5x (`WolfDxArcKey.hpp:v2::calcKey`)
        _ => derive_pro_v2_key(gamefile_bytes),
    }
}
