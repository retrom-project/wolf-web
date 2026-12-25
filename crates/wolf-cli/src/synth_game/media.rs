//! Procedural RGBA PNG image sprites/tilesets and streaming PCM WAV BGM synthesis.

use std::f64::consts::TAU;

use wolf_media::{RgbaImage, encode_png};

use super::binary::{push_u16, push_u32};

fn encode_procedural_png(
    width: u32,
    height: u32,
    mut pixel_fn: impl FnMut(u32, u32) -> [u8; 4],
) -> Result<Vec<u8>, String> {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            pixels.extend_from_slice(&pixel_fn(x, y));
        }
    }
    encode_png(&RgbaImage {
        width,
        height,
        pixels,
    })
    .map_err(|e| format!("failed to encode procedural PNG ({width}x{height}): {e}"))
}

/// 256×32 base tileset PNG: tile 0 = royal blue (Map 0), tile 1 = emerald green (Map 1),
/// tile 2 = crimson warning checker (Map 2 hazard room).
pub(super) fn build_base_tileset_png() -> Result<Vec<u8>, String> {
    encode_procedural_png(256, 32, |x, y| {
        let even = ((x / 8) + (y / 8)).is_multiple_of(2);
        if x < 32 {
            if even {
                [28, 68, 140, 255]
            } else {
                [20, 52, 118, 255]
            }
        } else if x < 64 {
            if even {
                [34, 152, 82, 255]
            } else {
                [26, 126, 68, 255]
            }
        } else if even {
            [156, 44, 52, 255]
        } else {
            [122, 32, 40, 255]
        }
    })
}

/// 96×128 3-frame × 4-direction hero CharaChip sprite PNG.
pub(super) fn build_hero_png() -> Result<Vec<u8>, String> {
    encode_procedural_png(96, 128, |x, y| {
        let lx = x % 32;
        let ly = y % 32;
        if (4..28).contains(&lx) && (4..28).contains(&ly) {
            [250, 210, 40, 255]
        } else {
            [0, 0, 0, 0]
        }
    })
}

/// 220×48 bordered split-color banner PNG for picture rendering checks.
pub(super) fn build_banner_png() -> Result<Vec<u8>, String> {
    encode_procedural_png(220, 48, |x, y| {
        if !(3..217).contains(&x) || !(3..45).contains(&y) {
            [255, 255, 255, 255]
        } else if x < 110 {
            [220, 80, 40, 255]
        } else {
            [40, 140, 220, 255]
        }
    })
}

/// 320×240 horizontal gradient wipe mask PNG for `op=160`/`161`/`162` transitions.
pub(super) fn build_wipe_mask_png() -> Result<Vec<u8>, String> {
    encode_procedural_png(320, 240, |x, _| {
        let v = ((x * 255) / 319) as u8;
        [v, v, v, 255]
    })
}

/// Synthesizes a deterministic 16-bit stereo 22.05 kHz PCM WAV chord (`duration_secs` seconds).
///
/// At `duration_secs >= 1`, the WAV exceeds `2 * 12 KiB = 24 KiB`, exercising DXA v8
/// `huffman_kb = 12` segmented edge-Huffman streaming (`DxaEdgeHuffmanSource`).
pub(super) fn build_wav_bgm(duration_secs: u32) -> Vec<u8> {
    let sample_rate = 22_050u32;
    let secs = duration_secs.max(1);
    let mut one_sec = Vec::with_capacity((sample_rate * 4) as usize);
    for i in 0..sample_rate {
        let t = f64::from(i) / f64::from(sample_rate);
        let s = 0.25 * (TAU * 261.63 * t).sin()
            + 0.20 * (TAU * 329.63 * t).sin()
            + 0.15 * (TAU * 392.00 * t).sin();
        let val = (s * 24_000.0).round().clamp(-32_767.0, 32_767.0) as i16;
        one_sec.extend_from_slice(&val.to_le_bytes());
        one_sec.extend_from_slice(&val.to_le_bytes());
    }
    let pcm_len = one_sec.len() * (secs as usize);
    let mut out = Vec::with_capacity(44 + pcm_len);
    out.extend_from_slice(b"RIFF");
    push_u32(&mut out, 36 + pcm_len as u32);
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    push_u32(&mut out, 16);
    push_u16(&mut out, 1); // PCM
    push_u16(&mut out, 2); // stereo
    push_u32(&mut out, sample_rate);
    push_u32(&mut out, sample_rate * 4);
    push_u16(&mut out, 4);
    push_u16(&mut out, 16);
    out.extend_from_slice(b"data");
    push_u32(&mut out, pcm_len as u32);
    for _ in 0..secs {
        out.extend_from_slice(&one_sec);
    }
    out
}
