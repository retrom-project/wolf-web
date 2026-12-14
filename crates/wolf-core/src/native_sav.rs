//! Native WOLF RPG Editor 2.x & 3.x `.sav` binary decryption, checksum verification,
//! and payload reader (`sub_99A710` / `sub_998350` / `woditor.wasm:f6382`).
//!
//! Enables read-only `op=221` inspection and `op=222` copy-on-write patching of pre-bundled
//! native WOLF `.sav` files (e.g. `Save/SaveData99.sav`, `Save/System.sav`, `Save/SaveData`)
//! across modes `0x00` (2.x LCG), `0x01` (MT19937 raw), `0x02` (3.31+ MT19937 + LZ4), and
//! `0x03` (3.5+ 20-byte swap + MT19937 + LZ4).

use std::collections::BTreeMap;

use wolf_data::{
    Database, DatabaseRow, DatabaseType, Span, TextEncoding, WolfString, decode_block, decode_bytes,
};

use crate::arithmetic::DatabaseKind;
use crate::save::{SAVE_FORMAT_VERSION, SaveHeader};
use crate::world::{DatabaseBank, WorldState};

const MAX_SAV_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;
const MAX_SAV_COUNT: usize = 2_000_000;
const SAV_MARKER: u8 = 0x19;
const CDB_MARKER: u8 = 111;
const CDB_TYPE_SEPARATOR: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];

/// Decoded native WOLF `.sav` metadata + full [`WorldState`] view.
#[derive(Debug, Clone)]
pub struct DecodedNativeSav {
    pub title: String,
    pub save_version: u16,
    pub map_id: u32,
    pub world: WorldState,
}

struct MsvcRng {
    state: u32,
}

impl MsvcRng {
    const fn new(seed: u32) -> Self {
        Self { state: seed }
    }

    fn next_u15(&mut self) -> u32 {
        self.state = self.state.wrapping_mul(214_013).wrapping_add(2_531_011);
        (self.state >> 16) & 0x7FFF
    }
}

struct Mt19937 {
    mt: [u32; 624],
    index: usize,
}

impl Mt19937 {
    fn new(seed: u32) -> Self {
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

    fn next_u32(&mut self) -> u32 {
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

struct SavReader<'a> {
    data: &'a [u8],
    pos: usize,
    is_utf8: bool,
}

impl<'a> SavReader<'a> {
    const fn new(data: &'a [u8], is_utf8: bool) -> Self {
        Self {
            data,
            pos: 0,
            is_utf8,
        }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        let _ = self.take(n)?;
        Some(())
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn i8(&mut self) -> Option<i8> {
        Some(self.u8()? as i8)
    }

    fn u16(&mut self) -> Option<u16> {
        let b = self.take(2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }

    fn i16(&mut self) -> Option<i16> {
        Some(self.u16()? as i16)
    }

    fn u32(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> Option<i32> {
        Some(self.u32()? as i32)
    }

    fn peek_i32(&self) -> Option<i32> {
        let end = self.pos.checked_add(4)?;
        let b = self.data.get(self.pos..end)?;
        Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn count_i32(&mut self) -> Option<usize> {
        let raw = self.i32()?;
        let n = usize::try_from(raw).ok()?;
        (n <= MAX_SAV_COUNT).then_some(n)
    }

    fn count_u32(&mut self) -> Option<usize> {
        let n = self.u32()? as usize;
        (n <= MAX_SAV_COUNT).then_some(n)
    }

    fn decode_str_bytes(&self, raw: &[u8]) -> String {
        let mut trimmed = raw;
        while let Some((&0, rest)) = trimmed.split_last() {
            trimmed = rest;
        }
        let enc = if self.is_utf8 {
            TextEncoding::Utf8
        } else {
            TextEncoding::Cp932
        };
        decode_bytes(trimmed, enc, self.is_utf8).0
    }

    fn str_u32(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        Some(self.decode_str_bytes(b))
    }

    fn wolf_str_u32(&mut self) -> Option<WolfString> {
        let start = self.pos;
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        let enc = if self.is_utf8 {
            TextEncoding::Utf8
        } else {
            TextEncoding::Cp932
        };
        Some(WolfString::from_raw(
            b.to_vec(),
            Span::new(start, self.pos),
            enc,
            self.is_utf8,
        ))
    }

    fn str_u16(&mut self) -> Option<String> {
        let raw = self.i16()?;
        let n = usize::try_from(raw).ok()?;
        let b = self.take(n)?;
        Some(self.decode_str_bytes(b))
    }
}

fn skip_move_route(r: &mut SavReader<'_>) -> Option<()> {
    r.skip(6)?;
    let cnt = r.count_i32()?;
    for _ in 0..cnt {
        let _cmd = r.u8()?;
        let na = usize::from(r.u8()?);
        r.skip(na.checked_mul(4)?)?;
        let ns = usize::from(r.u8()?);
        r.skip(ns)?;
    }
    Some(())
}

fn skip_chara(r: &mut SavReader<'_>, sver: u16) -> Option<()> {
    r.skip(4 * 4 + 1)?;
    if sver >= 158 {
        r.skip(8)?;
    }
    r.skip(4)?;
    let _img = r.str_u16()?;
    r.skip(2 * 4 + 2)?;
    skip_move_route(r)?;
    skip_move_route(r)?;
    r.skip(2 * 6 + 3)?;
    let n_move = r.count_i32()?;
    r.skip(n_move.checked_mul(4)?)?;
    if sver >= 112 {
        r.skip(2)?;
    }
    if sver >= 115 {
        r.skip(16)?;
    }
    if sver >= 120 {
        r.skip(4)?;
    }
    if sver >= 133 {
        r.skip(12)?;
    }
    if sver >= 138 {
        let raw_route = r.i16()?;
        let n_route = usize::try_from(raw_route).ok()?;
        if sver < 147 {
            for _ in 0..n_route {
                let _ = r.str_u16()?;
            }
        } else {
            for _ in 0..n_route {
                r.skip(4)?;
                let _ = r.str_u16()?;
            }
        }
        r.skip(4 + 1 + 4 + 4)?;
    }
    if sver >= 139 {
        r.skip(4)?;
    }
    if sver >= 140 {
        r.skip(4)?;
    }
    if sver >= 147 {
        let n1 = r.count_i32()?;
        for _ in 0..n1 {
            let n2 = r.count_i32()?;
            r.skip(n2.checked_mul(8)?)?;
        }
    }
    if sver >= 148 {
        r.skip(4)?;
    }
    if sver >= 150 && r.i32()? != 0 {
        r.skip(24)?;
    }
    if sver >= 152 {
        r.skip(4)?;
    }
    if sver >= 157 && r.u8()? != 0 {
        r.skip(32)?;
    }
    Some(())
}

fn read_sec1_xy_arrays(r: &mut SavReader<'_>, sver: u16, world: &mut WorldState) -> Option<()> {
    if sver < 147 {
        return Some(());
    }
    let c1 = r.count_i32()?;
    for _ in 0..c1 {
        let key = r.i32()?;
        let nr = usize::from(r.u16()?);
        let mut grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
        for x in 0..nr {
            let nc = usize::from(r.u16()?);
            let mut col = BTreeMap::new();
            for y in 0..nc {
                let v = r.i32()?;
                if v != 0 {
                    col.insert(y as u32, v);
                }
            }
            if !col.is_empty() {
                grid.insert(x as u32, col);
            }
        }
        if !grid.is_empty() {
            world.xy_arrays_num.insert(key, grid);
        }
    }
    let c2 = r.count_i32()?;
    for _ in 0..c2 {
        let key = r.str_u32()?;
        let nr = usize::from(r.u16()?);
        let mut grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
        for x in 0..nr {
            let nc = usize::from(r.u16()?);
            let mut col = BTreeMap::new();
            for y in 0..nc {
                let v = r.i32()?;
                if v != 0 {
                    col.insert(y as u32, v);
                }
            }
            if !col.is_empty() {
                grid.insert(x as u32, col);
            }
        }
        if !grid.is_empty() && !key.is_empty() {
            world.xy_arrays_str.insert(key, grid);
        }
    }
    Some(())
}

fn read_sec2_map(r: &mut SavReader<'_>, sver: u16) -> Option<i32> {
    let map_id = r.i32()?;
    let _x = r.i32()?;
    let _y = r.i32()?;
    if sver >= 105 {
        let mw = usize::try_from(r.i32()?).ok()?;
        let mh = usize::try_from(r.i32()?).ok()?;
        let layers = if sver >= 147 {
            usize::try_from(r.i32()?).ok()?
        } else {
            3
        };
        if r.peek_i32()? == -1 {
            r.skip(4)?;
        } else {
            let tile_bytes = layers.checked_mul(mw)?.checked_mul(mh)?.checked_mul(4)?;
            r.skip(tile_bytes)?;
        }
    }
    let _base_tile = r.str_u32()?;
    let n_auto = if sver >= 138 {
        31
    } else if sver >= 115 {
        15
    } else {
        7
    };
    for _ in 0..n_auto {
        let _ = r.str_u32()?;
    }
    let n_tags = r.count_i32()?;
    let tag_stride = if sver >= 100 { 4usize } else { 1usize };
    r.skip(n_tags.checked_mul(tag_stride)?)?;
    let n_ev = r.count_i32()?;
    for _ in 0..n_ev {
        skip_chara(r, sver)?;
        if sver >= 156 && r.u8()? != 0 {
            let _ = r.str_u16()?;
        }
    }
    if sver >= 114 {
        r.skip(4 * 11)?;
        let n_extra = r.count_i32()?;
        r.skip(n_extra.checked_mul(4)?)?;
    }
    Some(map_id)
}

fn read_sec3_system(r: &mut SavReader<'_>, sver: u16, world: &mut WorldState) -> Option<()> {
    r.skip(2)?;
    world.systems.set_number(29, r.i32()?);
    r.skip(8)?;
    if sver < 147 {
        r.skip(4)?;
    } else {
        let cnt = r.count_i32()?;
        r.skip(cnt.checked_mul(8)?)?;
    }
    r.skip(8)?;
    for idx in [0, 1, 2, 3, 4, 17, 18, 19, 7] {
        world.systems.set_number(idx, r.i32()?);
    }
    r.skip(18 + 2 + 2 + 6 + 2 + 2)?;
    world.systems.set_number(8, r.i32()?);
    for idx in [66, 67, 68, 61, 62, 63, 64, 65] {
        world.systems.set_number(idx, r.i32()?);
    }
    r.skip(1)?;
    world.systems.set_number(36, i32::from(r.i16()?));
    world.systems.set_number(15, r.i32()?);
    world.systems.set_number(16, r.i32()?);
    world.systems.set_number(5, i32::from(r.i16()?));
    world.systems.set_number(6, i32::from(r.i16()?));
    world.systems.set_number(40, i32::from(r.i16()?));
    world.systems.set_number(41, i32::from(r.i16()?));
    world.systems.set_number(9, r.i32()?);
    world.systems.set_number(11, r.i32()?);
    world.systems.set_number(10, r.i32()?);
    world.systems.set_number(14, i32::from(r.i8()?));
    if sver <= 96 {
        r.skip(4)?;
    }
    r.skip(4)?;
    if sver >= 98 {
        r.skip(4)?;
        world.systems.set_number(73, r.i32()?);
    }
    if sver >= 100 {
        r.skip(4 + 4 + 1)?;
        let n_s = r.count_i32()?;
        for _ in 0..n_s {
            let _ = r.str_u32()?;
        }
        let n_i = r.count_i32()?;
        for i in 0..n_i {
            let val = r.i32()?;
            if i < 5 {
                world.systems.set_number(87 + i as i32, val);
            }
        }
        r.skip(12)?;
        world.systems.set_number(59, r.i32()?);
        world.systems.set_number(60, r.i32()?);
    }
    if sver >= 101 {
        r.skip(24)?;
    }
    if sver >= 102 {
        world.systems.set_number(37, i32::from(r.i16()?));
    }
    if sver >= 103 {
        let _ = r.str_u16()?;
        let _ = r.str_u16()?;
    }
    if sver >= 104 {
        world.systems.set_number(28, r.i32()?);
    }
    if sver >= 106 {
        world.systems.set_number(100, r.i32()?);
        world.systems.set_number(101, r.i32()?);
        world.systems.set_number(102, r.i32()?);
    }
    if sver >= 108 {
        let _ = r.str_u16()?;
        r.skip(12)?;
        if sver >= 147 {
            r.skip(4)?;
        }
        if sver < 147 {
            let _ = r.str_u16()?;
            r.skip(12)?;
        } else {
            let cnt = r.count_i32()?;
            for _ in 0..cnt {
                r.skip(4)?;
                let _ = r.str_u16()?;
                r.skip(16)?;
            }
        }
    }
    if sver >= 109 {
        let _ = r.str_u16()?;
        let _ = r.str_u16()?;
        world.systems.set_number(74, i32::from(r.u8()? != 0));
    }
    if sver >= 110 {
        r.skip(1)?;
    }
    if sver >= 119 {
        let _ = r.str_u16()?;
        let _ = r.str_u16()?;
        let _ = r.str_u16()?;
    }
    if sver >= 121 {
        world.systems.set_number(34, r.i32()?);
    }
    if sver >= 122 {
        world.systems.set_number(42, r.i32()?);
    }
    if sver >= 124 {
        world.systems.set_number(49, r.i32()?);
    }
    if sver >= 126 {
        r.skip(4)?;
    }
    if sver >= 128 {
        world.systems.set_number(121, r.i32()?);
    }
    if sver >= 129 {
        world.systems.set_number(123, r.i32()?);
        world.systems.set_number(125, r.i32()?);
    }
    if sver >= 130 {
        world.systems.set_number(122, r.i32()?);
    }
    if sver >= 131 {
        world.systems.set_number(127, r.i32()?);
    }
    if sver >= 132 {
        world.systems.set_number(129, r.i32()?);
        world.systems.set_number(130, r.i32()?);
        world.systems.set_number(131, r.i32()?);
        world.systems.set_number(132, r.i32()?);
    }
    if sver >= 134 {
        world.systems.set_number(134, i32::from(r.u8()?));
    }
    if sver >= 136 {
        world.systems.set_number(135, i32::from(r.u8()?));
    }
    if sver >= 137 {
        r.skip(4 * 4 + 4 * 12 * 2)?;
    }
    if sver >= 138 {
        r.skip(4)?;
        world.systems.set_number(26, r.i32()?);
        world.systems.set_number(27, r.i32()?);
        r.skip(4)?;
        let _ = r.str_u32()?;
        let n_s2 = r.count_i32()?;
        for _ in 0..n_s2 {
            let _ = r.str_u32()?;
        }
    }
    if sver >= 141 {
        r.skip(14 + 256 + 2)?;
    }
    if sver >= 142 {
        r.skip(4)?;
    }
    if sver >= 146 {
        let c1 = r.count_i32()?;
        for _ in 0..c1 {
            let c2 = r.count_i32()?;
            if sver < 147 {
                for _ in 0..c2 {
                    let _ = r.str_u32()?;
                }
            } else {
                for _ in 0..c2 {
                    r.skip(4)?;
                    let _ = r.str_u32()?;
                }
            }
        }
    }
    if sver >= 147 {
        let c3 = r.count_i32()?;
        for _ in 0..c3 {
            let _ = r.str_u32()?;
            let _ = r.str_u32()?;
        }
        r.skip(4)?;
    }
    if sver >= 151 {
        world.systems.set_number(140, r.i32()?);
    }
    if sver >= 153 {
        world.systems.set_number(38, r.i32()?);
    }
    if sver >= 159 {
        world.systems.set_number(163, r.i32()?);
    }
    if sver >= 147 {
        let cnt = r.count_i32()?;
        if cnt > 0 {
            world.systems.set_number(150, r.i32()?);
            if cnt > 1 {
                r.skip((cnt - 1).checked_mul(4)?)?;
            }
        }
    }
    Some(())
}

fn read_sec4_vars(
    r: &mut SavReader<'_>,
    sver: u16,
    saved_map_id: Option<u32>,
    world: &mut WorldState,
) -> Option<()> {
    let seed_val = r.i32()?;
    let seed = (seed_val as u32) % 2_147_483_647;
    world.rng.set_state(if seed == 0 { 1 } else { seed });

    // Map event self variables
    let n_maps = r.count_i32()?;
    for map_idx in 0..n_maps {
        let n_evs = r.count_i32()?;
        for ev_idx in 0..n_evs {
            let cnt = usize::from(r.u8()?);
            for slot in 0..cnt {
                let val = r.i32()?;
                if val != 0 {
                    world
                        .map_events
                        .entry((map_idx as u32, ev_idx as u32))
                        .or_default()
                        .set_number(slot as i32, val);
                    if saved_map_id == Some(map_idx as u32) {
                        world
                            .events
                            .entry(ev_idx as u32)
                            .or_default()
                            .set_number(slot as i32, val);
                    }
                }
            }
        }
    }

    // Global numeric banks V0..V9 (bank * 100_000 + idx)
    let n_vbanks = r.count_i32()?;
    for bank in 0..n_vbanks {
        let nv = r.count_i32()?;
        for idx in 0..nv {
            let val = r.i32()?;
            if val != 0 {
                let flat = (bank as i32)
                    .checked_mul(100_000)
                    .and_then(|b| b.checked_add(idx as i32))?;
                world.globals.set_number(flat, val);
            }
        }
    }

    // Global string variables S[0..]
    let n_strs = r.count_i32()?;
    for idx in 0..n_strs {
        let s = if sver < 111 {
            r.str_u16()?
        } else {
            r.str_u32()?
        };
        if !s.is_empty() {
            let _ = world.globals.set_string(idx as i32, s);
        }
    }

    // Common event self numeric slots (flat = ce_id * 100 + slot)
    let n_ce_i = r.count_i32()?;
    for ce_idx in 0..n_ce_i {
        let cnt = usize::from(r.u8()?);
        for slot in 0..cnt {
            let val = r.i32()?;
            if val != 0 && slot < 100 {
                let flat = (ce_idx as i32)
                    .checked_mul(100)
                    .and_then(|b| b.checked_add(slot as i32))?;
                world.commons.set_number(flat, val);
            }
        }
    }

    // Common event self string slots 5..=9 (flat = ce_id * 100 + 5 + i)
    let n_ce_s = r.count_i32()?;
    for ce_idx in 0..n_ce_s {
        let cnt = usize::from(r.u8()?);
        for i in 0..cnt {
            let s = if sver < 111 {
                r.str_u16()?
            } else {
                r.str_u32()?
            };
            if !s.is_empty() && i < 5 {
                let flat = (ce_idx as i32)
                    .checked_mul(100)
                    .and_then(|b| b.checked_add(5 + i as i32))?;
                let _ = world.commons.set_string(flat, s);
            }
        }
    }

    if sver >= 149 {
        let nf = r.count_i32()?;
        r.skip(nf.checked_mul(5)?)?;
    }
    Some(())
}

fn skip_sec5_hero(r: &mut SavReader<'_>, sver: u16) -> Option<()> {
    skip_chara(r, sver)?;
    let n_fol = r.count_i32()?;
    for _ in 0..n_fol {
        skip_chara(r, sver)?;
    }
    r.skip(2)?;
    let n1 = r.count_i32()?;
    r.skip(n1.checked_mul(4)?)?;
    if sver >= 138 {
        let n2 = r.count_i32()?;
        r.skip(n2.checked_mul(8)?)?;
    }
    Some(())
}

fn skip_pic(r: &mut SavReader<'_>, sver: u16) -> Option<()> {
    r.skip(4 + 1 + 1 + 2)?;
    let _pic_type = r.u8()?;
    r.skip(1)?;
    let _ = r.str_u16()?;
    r.skip(8)?;
    if sver >= 154 {
        r.skip(8)?;
    }
    r.skip(8)?;
    r.skip(8)?;
    if sver >= 155 {
        r.skip(4)?;
    }
    r.skip(12)?;
    r.skip(8)?;
    if sver >= 155 {
        r.skip(8)?;
    }
    r.skip(4)?;
    if sver >= 155 {
        r.skip(4)?;
    }
    r.skip(6 * 4)?;
    if sver >= 105 {
        r.skip(18 * 4)?;
    }
    if sver >= 107 {
        r.skip(1)?;
    }
    if sver >= 114 {
        r.skip(2 + 4 * 4 + 4 * 4)?;
        if sver >= 154 {
            r.skip(4 * 4 + 4 * 4)?;
        }
    }
    if sver >= 115 {
        r.skip(4 * 4)?;
    }
    if sver >= 116 {
        r.skip(5 * 4)?;
    }
    if sver >= 117 {
        r.skip(12 * 4)?;
    }
    if sver >= 118 {
        r.skip(3 * 4)?;
    }
    if sver >= 129 {
        r.skip(21 * 4)?;
    }
    if sver >= 135 {
        r.skip(5 * 4)?;
    }
    if sver >= 137 {
        let n1 = r.count_i32()?;
        for _ in 0..n1 {
            let n2 = r.count_i32()?;
            r.skip(n2.checked_mul(4)?)?;
        }
        r.skip(7 * 4)?;
    }
    if sver >= 143 {
        r.skip(4)?;
    }
    if sver >= 145 {
        r.skip(4)?;
    }
    if sver >= 157 && r.u8()? != 0 {
        r.skip(13 * 4)?;
    }
    Some(())
}

fn skip_sec6_pictures(r: &mut SavReader<'_>, sver: u16) -> Option<()> {
    let raw_pics = r.i16()?;
    let n_pics = usize::try_from(raw_pics).ok()?;
    for _ in 0..n_pics {
        skip_pic(r, sver)?;
    }
    if sver >= 147 {
        let n = r.count_i32()?;
        for _ in 0..n {
            let _ = r.str_u32()?;
            r.skip(12)?;
        }
    }
    Some(())
}

fn read_sec7_cdb(r: &mut SavReader<'_>, is_utf8: bool) -> Option<Database> {
    if r.u8()? != CDB_MARKER {
        return None;
    }
    let n_types = r.count_i32()?;
    let mut types = Vec::with_capacity(n_types.min(1024));
    for _ in 0..n_types {
        let start = r.pos;
        if r.take(4)? != CDB_TYPE_SEPARATOR {
            return None;
        }
        let tag = r.u32()?;
        let fc = r.count_u32()?;
        // In `.sav` Sec 7 CDB, native `byte_EFD68C == 1`, so `extra` string is NEVER present.
        let mut fields = Vec::with_capacity(fc.min(1024));
        for _ in 0..fc {
            fields.push(r.u32()?);
        }
        let n_int = fields
            .iter()
            .filter(|&&f| (1000..2000).contains(&f))
            .count();
        let n_str = fields
            .iter()
            .filter(|&&f| (2000..3000).contains(&f))
            .count();
        let n_rows = r.count_u32()?;
        let mut rows = Vec::with_capacity(n_rows.min(1024));
        for _ in 0..n_rows {
            let row_start = r.pos;
            let mut integers = Vec::with_capacity(n_int.min(256));
            for _ in 0..n_int {
                integers.push(r.i32()?);
            }
            let mut strings = Vec::with_capacity(n_str.min(256));
            for _ in 0..n_str {
                strings.push(r.wolf_str_u32()?);
            }
            rows.push(DatabaseRow {
                span: Span::new(row_start, r.pos),
                integers,
                strings,
            });
        }
        types.push(DatabaseType {
            span: Span::new(start, r.pos),
            tag,
            extra: None,
            fields,
            rows,
        });
    }
    Some(Database {
        version: 0xC4,
        is_utf8,
        compressed: false,
        had_guidelines_notice: false,
        types,
        terminator: 0xC4,
    })
}

fn skip_sec8_trail(r: &mut SavReader<'_>) -> Option<()> {
    let flag = r.u8()?;
    if flag == 1 {
        let cnt = r.count_u32()?;
        for _ in 0..cnt {
            let k = r.u8()?;
            if k < 0xFA {
                r.skip(1)?;
            } else {
                r.skip(4)?;
            }
        }
    }
    Some(())
}

/// Fully decodes a native WOLF 2.x/3.x `.sav` binary into a [`DecodedNativeSav`] view containing
/// all persisted `Sys[]`, `V[]`, `S[]`, `EvSelf`, `CSelf`, `XY`, and `CDB` tables.
///
/// Matches native `sub_99A710`: sets synthetic `Sys[24] = 1` ONLY after verifying decryption,
/// checksum (`sub_998350`), full section parse, and exact trailing `0x19` EOF marker.
pub fn decode_native_sav(
    raw: &[u8],
    template_databases: &DatabaseBank,
) -> Option<DecodedNativeSav> {
    let (is_utf8, payload) = decrypt_native_sav(raw)?;
    let mut r = SavReader::new(&payload, is_utf8);
    if r.u8()? != SAV_MARKER {
        return None;
    }
    let title = r.str_u16()?;
    let save_version = r.u16()?;

    let mut world = WorldState::new();
    read_sec1_xy_arrays(&mut r, save_version, &mut world)?;
    let raw_map_id = read_sec2_map(&mut r, save_version)?;
    let saved_map_id = u32::try_from(raw_map_id).ok();
    world.active_map_id = saved_map_id;
    read_sec3_system(&mut r, save_version, &mut world)?;
    read_sec4_vars(&mut r, save_version, saved_map_id, &mut world)?;
    skip_sec5_hero(&mut r, save_version)?;
    skip_sec6_pictures(&mut r, save_version)?;
    let cdb = read_sec7_cdb(&mut r, is_utf8)?;
    skip_sec8_trail(&mut r)?;

    // Exact trailing `0x19` marker at EOF (`sub_99A710` `0x99bd2a`)
    if r.u8()? != SAV_MARKER || r.pos != payload.len() {
        return None;
    }

    // Populate Mutable DB from Sec 7 CDB (preserving `.project` metadata from `template_databases`,
    // or seeding default mutable tables when Sec 7 CDB has 0 types, e.g. `YAMIKKO SaveData99.sav`).
    if cdb.types.is_empty() {
        world
            .databases
            .init_default_mutable_from(template_databases);
    } else if world
        .databases
        .load_mutable_overlay_from_native_sav(&cdb, template_databases)
        .is_err()
    {
        let _ = world.databases.load(DatabaseKind::Mutable, &cdb, None);
    }
    world.databases.attach_boot_static_from(template_databases);

    // Synthetic `Sys[24] = 1` confirms valid existing save (`sub_99A710` `0x99bd2a`).
    world.systems.set_number(24, 1);

    Some(DecodedNativeSav {
        title,
        save_version,
        map_id: saved_map_id.unwrap_or(0),
        world,
    })
}

/// Decodes a native WOLF `.sav` into a [`WorldState`] for `op=221` / `op=222`.
pub fn decode_native_sav_world(
    raw: &[u8],
    template_databases: &DatabaseBank,
) -> Option<WorldState> {
    decode_native_sav(raw, template_databases).map(|d| d.world)
}

/// Inspects a native WOLF `.sav` header without exposing a foreign-game mismatch.
pub fn inspect_native_sav_header(raw: &[u8], expected_identity: &str) -> Option<SaveHeader> {
    let (is_utf8, payload) = decrypt_native_sav(raw)?;
    let mut r = SavReader::new(&payload, is_utf8);
    if r.u8()? != SAV_MARKER {
        return None;
    }
    let _title = r.str_u16()?;
    let save_version = r.u16()?;
    let mut dummy = WorldState::new();
    read_sec1_xy_arrays(&mut r, save_version, &mut dummy)?;
    let raw_map_id = read_sec2_map(&mut r, save_version)?;
    Some(SaveHeader {
        format_version: SAVE_FORMAT_VERSION,
        game_identity: expected_identity.to_owned(),
        map_id: u32::try_from(raw_map_id).unwrap_or(0),
        tick_count: 0,
        player_tile: [0, 0],
        variable_patch_only: false,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn push_u16(out: &mut Vec<u8>, v: u16) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    fn push_u32(out: &mut Vec<u8>, v: u32) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    fn push_i32(out: &mut Vec<u8>, v: i32) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    fn push_str_u16(out: &mut Vec<u8>, s: &str) {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        push_u16(out, b.len() as u16);
        out.extend_from_slice(&b);
    }
    fn push_str_u32(out: &mut Vec<u8>, s: &str) {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        push_u32(out, b.len() as u32);
        out.extend_from_slice(&b);
    }
    fn push_minimal_chara(out: &mut Vec<u8>) {
        // sver = 146 minimal chara
        out.extend_from_slice(&[0u8; 4 * 4 + 1 + 4]);
        push_str_u16(out, "");
        out.extend_from_slice(&[0u8; 2 * 4 + 2]);
        // 2 empty move routes
        for _ in 0..2 {
            out.extend_from_slice(&[0u8; 6]);
            push_i32(out, 0);
        }
        out.extend_from_slice(&[0u8; 2 * 6 + 3]);
        push_i32(out, 0); // n_move
        out.extend_from_slice(&[0u8; 2 + 16 + 4 + 12]); // 112..133
        push_u16(out, 0); // 138 n_route
        out.extend_from_slice(&[0u8; 4 + 1 + 4 + 4 + 4 + 4]); // 138..140
    }

    pub(crate) fn build_synthetic_sver146_payload(v_val: i32, s0: &str, cdb_int: i32) -> Vec<u8> {
        let mut p = Vec::new();
        p.push(SAV_MARKER);
        push_str_u16(&mut p, "UnitTestGame");
        push_u16(&mut p, 146);

        // Sec 2: Map (sver=146 < 147 => 3 layers, -1 sentinel)
        push_i32(&mut p, 5); // map_id
        push_i32(&mut p, 0);
        push_i32(&mut p, 0);
        push_i32(&mut p, 10);
        push_i32(&mut p, 10);
        push_i32(&mut p, -1); // no tiles
        push_str_u32(&mut p, "");
        for _ in 0..31 {
            push_str_u32(&mut p, "");
        }
        push_i32(&mut p, 0); // n_tags
        push_i32(&mut p, 0); // n_ev
        p.extend_from_slice(&[0u8; 4 * 11]);
        push_i32(&mut p, 0); // n_extra

        // Sec 3: System (sver = 146)
        p.extend_from_slice(&[0u8; 2]);
        push_i32(&mut p, 0); // Sys[29]
        p.extend_from_slice(&[0u8; 8 + 4 + 8]); // +2260,+2268, <147 4B, v231/v234
        for _ in 0..9 {
            push_i32(&mut p, -1); // 0,1,2,3,4,17,18,19,7
        }
        p.extend_from_slice(&[0u8; 18 + 2 + 2 + 6 + 2 + 2]);
        push_i32(&mut p, 20); // Sys[8]
        for _ in 0..8 {
            push_i32(&mut p, 0);
        }
        p.push(0); // +2416
        push_u16(&mut p, 0); // 36
        push_i32(&mut p, 16); // 15
        push_i32(&mut p, 5); // 16
        push_u16(&mut p, 0); // 5
        push_u16(&mut p, 0); // 6
        push_u16(&mut p, 0); // 40
        push_u16(&mut p, 0); // 41
        push_i32(&mut p, 100); // 9
        push_i32(&mut p, 0); // 11
        push_i32(&mut p, 1); // 10
        p.push(1); // 14
        p.extend_from_slice(&[0u8; 4 + 4]); // +2456, >=98
        push_i32(&mut p, 1); // Sys[73]
        p.extend_from_slice(&[0u8; 4 + 4 + 1]); // >=100
        push_i32(&mut p, 0); // n_s
        push_i32(&mut p, 0); // n_i
        p.extend_from_slice(&[0u8; 12 + 8]); // 12 + 59,60
        p.extend_from_slice(&[0u8; 24]); // 101
        push_u16(&mut p, 2); // 102 Sys[37]
        push_str_u16(&mut p, "");
        push_str_u16(&mut p, "");
        push_i32(&mut p, 0); // 104 Sys[28]
        push_i32(&mut p, 80); // 106 Sys[100]
        push_i32(&mut p, 80); // Sys[101]
        push_i32(&mut p, 100); // Sys[102]
        push_str_u16(&mut p, ""); // 108
        p.extend_from_slice(&[0u8; 12]);
        push_str_u16(&mut p, "");
        p.extend_from_slice(&[0u8; 12]);
        push_str_u16(&mut p, ""); // 109
        push_str_u16(&mut p, "");
        p.push(1); // Sys[74]
        p.push(0); // 110
        for _ in 0..3 {
            push_str_u16(&mut p, ""); // 119
        }
        for _ in 0..14 {
            push_i32(&mut p, 0); // 121..132 (34,42,49,skip,121,123,125,122,127,129,130,131,132) -> 13 ints!
        }
        p.truncate(p.len() - 4); // exact 13 ints
        p.push(1); // 134
        p.push(1); // 136
        p.extend_from_slice(&[0u8; 4 * 4 + 4 * 12 * 2]); // 137
        push_i32(&mut p, 0); // 138
        push_i32(&mut p, 14); // 26
        push_i32(&mut p, 14); // 27
        push_i32(&mut p, 0);
        push_str_u32(&mut p, "");
        push_i32(&mut p, 0); // n_s2
        p.extend_from_slice(&[0u8; 14 + 256 + 2]); // 141
        push_i32(&mut p, 0); // 142
        push_i32(&mut p, 0); // 146 c1

        // Sec 4: Vars
        push_i32(&mut p, 12345); // rng seed
        push_i32(&mut p, 0); // n_maps
        push_i32(&mut p, 2); // 2 V banks
        push_i32(&mut p, 30); // bank 0 (30 vars)
        for i in 0..30 {
            push_i32(&mut p, if i == 27 { v_val } else { 0 });
        }
        push_i32(&mut p, 2); // bank 1
        push_i32(&mut p, 0);
        push_i32(&mut p, 777);
        push_i32(&mut p, 1); // 1 S var
        push_str_u32(&mut p, s0);
        push_i32(&mut p, 1); // 1 CE int
        p.push(10);
        for i in 0..10 {
            push_i32(&mut p, if i == 3 { 99 } else { 0 });
        }
        push_i32(&mut p, 1); // 1 CE str
        p.push(5);
        for i in 0..5 {
            push_str_u32(&mut p, if i == 0 { "cs5" } else { "" });
        }

        // Sec 5: Hero
        push_minimal_chara(&mut p);
        push_i32(&mut p, 0); // n_fol
        p.extend_from_slice(&[0u8; 2]);
        push_i32(&mut p, 0); // n1
        push_i32(&mut p, 0); // n2 (sver>=138)

        // Sec 6: Pictures
        push_u16(&mut p, 0);

        // Sec 7: CDB (with tag=120_000 and NO extra string!)
        p.push(CDB_MARKER);
        push_i32(&mut p, 1);
        p.extend_from_slice(&CDB_TYPE_SEPARATOR);
        push_u32(&mut p, 120_000);
        push_u32(&mut p, 2); // 2 fields: 1 int + 1 str
        push_u32(&mut p, 1000);
        push_u32(&mut p, 2000);
        push_u32(&mut p, 1); // 1 row
        push_i32(&mut p, cdb_int);
        push_str_u32(&mut p, "saved_cdb_str");

        // Sec 8: Trail
        p.push(0);
        p.push(SAV_MARKER);
        p
    }

    pub(crate) fn encrypt_mode_01_or_03(payload: &[u8], mode: u8, s_byte: u8) -> Vec<u8> {
        let mut header = [0u8; 20];
        header[0] = 0x12;
        header[1] = 0x34;
        header[5] = 0x56;
        header[6] = 0x55; // UTF-8
        header[8] = mode;
        header[9] = s_byte;
        header[11] = 7;
        header[14] = 13;
        let xor_all = payload.iter().fold(0u8, |acc, &b| acc ^ b);
        let cksum = compute_sav_checksum(xor_all, s_byte);
        header[4] = (cksum >> 8) as u8;
        header[7] = (cksum & 0xFF) as u8;

        let mut buf = header.to_vec();
        if mode == 0x01 {
            buf.extend_from_slice(payload);
        } else {
            let mut single = Vec::new();
            let n = payload.len();
            if n < 15 {
                single.push((n as u8) << 4);
            } else {
                single.push(0xF0);
                let mut extra = n - 15;
                while extra >= 255 {
                    single.push(255);
                    extra -= 255;
                }
                single.push(extra as u8);
            }
            single.extend_from_slice(payload);
            push_u32(&mut buf, payload.len() as u32);
            push_u32(&mut buf, single.len() as u32);
            buf.extend_from_slice(&single);
        }

        let x = (u32::from(buf[0]) << 16) | (u32::from(buf[1]) << 8) | u32::from(buf[5]);
        let y = (x << 13) ^ x;
        let z = (y >> 17) ^ y;
        let mut mt = Mt19937::new((z << 5) ^ z);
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
        buf
    }

    #[test]
    fn native_sav_modes_00_01_02_03_checksums_and_full_payload_decode() {
        let payload = build_synthetic_sver146_payload(20, "日本語テスト", 4242);
        let bank = DatabaseBank::default();

        // Mode 0x00 (WOLF 2.x 3-seed MSVC LCG)
        let mut raw00 = vec![0u8; 20];
        raw00[0] = 5;
        raw00[3] = 9;
        raw00[6] = 0x55;
        raw00[8] = 0x00;
        raw00[9] = 17;
        raw00.extend_from_slice(&payload);
        for (seed, step) in [(raw00[0], 1usize), (raw00[3], 2), (raw00[9], 5)] {
            let mut rng = MsvcRng::new(u32::from(seed));
            let mut j = 20;
            while j < raw00.len() {
                raw00[j] ^= (rng.next_u15() >> 12) as u8;
                j += step;
            }
        }

        // Modes 0x01, 0x02, 0x03 covering all three checksum branches `s % 3 in {0, 1, 2}`
        let raw01 = encrypt_mode_01_or_03(&payload, 0x01, 33); // 33 % 3 == 0
        let raw02 = encrypt_mode_01_or_03(&payload, 0x02, 76); // 76 % 3 == 1
        let raw03 = encrypt_mode_01_or_03(&payload, 0x03, 101); // 101 % 3 == 2

        for (label, raw) in [
            ("mode 0x00", raw00),
            ("mode 0x01", raw01),
            ("mode 0x02", raw02),
            ("mode 0x03", raw03),
        ] {
            let decoded = decode_native_sav(&raw, &bank).expect(label);
            assert_eq!(decoded.title, "UnitTestGame", "{label}");
            assert_eq!(decoded.save_version, 146, "{label}");
            assert_eq!(decoded.map_id, 5, "{label}");
            assert_eq!(decoded.world.systems.number(24), 1, "{label}");
            assert_eq!(decoded.world.systems.number(100), 80, "{label}");
            assert_eq!(decoded.world.globals.number(27), 20, "{label}");
            assert_eq!(decoded.world.globals.number(100_001), 777, "{label}");
            assert_eq!(decoded.world.globals.string(0), "日本語テスト", "{label}");
            assert_eq!(decoded.world.commons.number(3), 99, "{label}");
            assert_eq!(decoded.world.commons.string(5), "cs5", "{label}");
            assert_eq!(
                decoded
                    .world
                    .databases
                    .read_number(crate::arithmetic::DatabaseAddress {
                        kind: DatabaseKind::Mutable,
                        type_id: 0,
                        row: 0,
                        field: 0,
                    })
                    .unwrap(),
                4242,
                "{label}"
            );
            assert_eq!(
                decoded
                    .world
                    .databases
                    .read_text(crate::arithmetic::DatabaseAddress {
                        kind: DatabaseKind::Mutable,
                        type_id: 0,
                        row: 0,
                        field: 1,
                    })
                    .unwrap(),
                "saved_cdb_str",
                "{label}"
            );
        }

        // Tampered checksum byte must be rejected!
        let mut bad = encrypt_mode_01_or_03(&payload, 0x03, 101);
        bad[4] ^= 0x01;
        assert!(decode_native_sav(&bad, &bank).is_none());
    }
}
