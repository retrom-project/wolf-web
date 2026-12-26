//! Local-corpus (`#[ignore]`) regression verification over real PC native WOLF `.sav` files
//! (supports standard ZIP and ZIP64 archives via seek-only central-directory scanning).

use super::*;
use crate::world::DatabaseBank;
use flate2::read::DeflateDecoder;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use wolf_data::TextEncoding;

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

/// Locates central directory `(entries, size, offset)` supporting both ZIP32 and ZIP64 EOCD.
fn read_zip_central_dir(f: &mut File, flen: u64) -> Option<(u64, Vec<u8>)> {
    let tail_len = flen.min(65_557) as usize;
    if tail_len < 22 {
        return None;
    }
    let tail_start = flen - tail_len as u64;
    f.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail).ok()?;
    let eocd = (0..=tail.len() - 22)
        .rev()
        .find(|&i| &tail[i..i + 4] == b"PK\x05\x06")?;

    let mut cd_entries = u64::from(read_u16_le(&tail, eocd + 10));
    let mut cd_sz = u64::from(read_u32_le(&tail, eocd + 12));
    let mut cd_off = u64::from(read_u32_le(&tail, eocd + 16));

    // Check ZIP64 EOCD locator (`PK\x06\x07`) immediately preceding EOCD when any field is sentinel.
    if eocd >= 20 && &tail[eocd - 20..eocd - 16] == b"PK\x06\x07" {
        let z64_off = read_u64_le(&tail, eocd - 12);
        if z64_off.saturating_add(56) <= flen {
            let mut z64 = [0u8; 56];
            f.seek(SeekFrom::Start(z64_off)).ok()?;
            f.read_exact(&mut z64).ok()?;
            if &z64[..4] == b"PK\x06\x06" {
                cd_entries = read_u64_le(&z64, 32);
                cd_sz = read_u64_le(&z64, 40);
                cd_off = read_u64_le(&z64, 48);
            }
        }
    }

    if cd_off.saturating_add(cd_sz) > flen || cd_sz > 64 * 1024 * 1024 {
        return None;
    }
    f.seek(SeekFrom::Start(cd_off)).ok()?;
    let mut cd = vec![0u8; cd_sz as usize];
    f.read_exact(&mut cd).ok()?;
    Some((cd_entries, cd))
}

/// Resolves ZIP64 extra field (`0x0001`) overrides for `(uncomp_sz, comp_sz, lfh_off)`.
fn resolve_zip64_extra(extra: &[u8], uncomp_raw: u32, comp_raw: u32, lfh_raw: u32) -> (u64, u64) {
    let mut comp_sz = u64::from(comp_raw);
    let mut lfh_off = u64::from(lfh_raw);
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let hdr = read_u16_le(extra, pos);
        let sz = usize::from(read_u16_le(extra, pos + 2));
        pos += 4;
        if pos + sz > extra.len() {
            break;
        }
        if hdr == 0x0001 {
            let mut p = pos;
            if uncomp_raw == u32::MAX && p + 8 <= pos + sz {
                p += 8;
            }
            if comp_raw == u32::MAX && p + 8 <= pos + sz {
                comp_sz = read_u64_le(extra, p);
                p += 8;
            }
            if lfh_raw == u32::MAX && p + 8 <= pos + sz {
                lfh_off = read_u64_le(extra, p);
            }
            break;
        }
        pos += sz;
    }
    (comp_sz, lfh_off)
}

fn read_zip_sav_entries(zip_path: &Path) -> Vec<(String, Vec<u8>)> {
    let Ok(mut f) = File::open(zip_path) else {
        return Vec::new();
    };
    let Ok(flen) = f.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    let Some((cd_entries, cd)) = read_zip_central_dir(&mut f, flen) else {
        return Vec::new();
    };

    let mut off = 0usize;
    let mut out = Vec::new();
    for _ in 0..cd_entries {
        if off + 46 > cd.len() || &cd[off..off + 4] != b"PK\x01\x02" {
            break;
        }
        let method = read_u16_le(&cd, off + 10);
        let comp_raw = read_u32_le(&cd, off + 20);
        let uncomp_raw = read_u32_le(&cd, off + 24);
        let n_len = usize::from(read_u16_le(&cd, off + 28));
        let x_len = usize::from(read_u16_le(&cd, off + 30));
        let c_len = usize::from(read_u16_le(&cd, off + 32));
        let lfh_raw = read_u32_le(&cd, off + 42);
        if off + 46 + n_len + x_len > cd.len() {
            break;
        }
        let name = String::from_utf8_lossy(&cd[off + 46..off + 46 + n_len]).into_owned();
        let extra = &cd[off + 46 + n_len..off + 46 + n_len + x_len];
        let (comp_sz, lfh_off) = resolve_zip64_extra(extra, uncomp_raw, comp_raw, lfh_raw);
        off += 46 + n_len + x_len + c_len;

        let lower = name.to_ascii_lowercase();
        let is_sav = Path::new(&name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sav"))
            || lower.ends_with("/savedata")
            || lower == "savedata";
        if !is_sav || comp_sz > 16 * 1024 * 1024 || lfh_off + 30 > flen {
            continue;
        }
        let mut lfh = [0u8; 30];
        if f.seek(SeekFrom::Start(lfh_off)).is_err() || f.read_exact(&mut lfh).is_err() {
            continue;
        }
        let data_off =
            lfh_off + 30 + u64::from(read_u16_le(&lfh, 26)) + u64::from(read_u16_le(&lfh, 28));
        if data_off.saturating_add(comp_sz) > flen || f.seek(SeekFrom::Start(data_off)).is_err() {
            continue;
        }
        let mut slice = vec![0u8; comp_sz as usize];
        if f.read_exact(&mut slice).is_err() {
            continue;
        }
        let raw = match method {
            0 => slice,
            8 => {
                let mut buf = Vec::new();
                if DeflateDecoder::new(slice.as_slice())
                    .read_to_end(&mut buf)
                    .is_err()
                {
                    continue;
                }
                buf
            }
            _ => continue,
        };
        out.push((name, raw));
    }
    out
}

fn collect_zip_paths(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_zip_paths(&path, out);
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        {
            out.push(path);
        }
    }
}

fn fingerprint(bytes: &[u8]) -> (usize, u64, u64) {
    let mut h1 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2 = 0x1000_0000_01b3u64;
    for &b in bytes {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(31).wrapping_add(u64::from(b));
    }
    (bytes.len(), h1, h2)
}

fn assert_redecoded_picture_matches(
    a: &NativePicture,
    b: &NativePicture,
    same_version: bool,
    tag: &str,
    entry_name: &str,
) {
    assert_eq!(a.id, b.id, "{tag} pic id {entry_name}");
    assert_eq!(a.deleting, b.deleting, "{tag} pic deleting {entry_name}");
    assert_eq!(a.deleted, b.deleted, "{tag} pic deleted {entry_name}");
    assert_eq!(a.pic_type, b.pic_type, "{tag} pic type {entry_name}");
    assert_eq!(a.position, b.position, "{tag} pic pos {entry_name}");
    assert_eq!(a.opacity, b.opacity, "{tag} pic opacity {entry_name}");
    assert_eq!(
        (a.scale_x, a.scale_y),
        (b.scale_x, b.scale_y),
        "{tag} pic scale {entry_name}"
    );
    assert_eq!(a.angle, b.angle, "{tag} pic angle {entry_name}");
    assert_eq!(
        a.map_relative, b.map_relative,
        "{tag} pic map_relative {entry_name}"
    );
    assert_eq!(a.masked, b.masked, "{tag} pic masked {entry_name}");
    assert_eq!(a.sharp, b.sharp, "{tag} pic sharp {entry_name}");
    assert_eq!(
        a.color_transition, b.color_transition,
        "{tag} pic tone {entry_name}"
    );
    assert_eq!(
        a.pattern_anim, b.pattern_anim,
        "{tag} pic pat_anim {entry_name}"
    );
    assert_eq!(
        a.conversion_filters, b.conversion_filters,
        "{tag} pic filters {entry_name}"
    );
    assert_eq!(
        a.draw_priority, b.draw_priority,
        "{tag} pic prio {entry_name}"
    );
    if same_version {
        assert_eq!(
            a.shape_meta, b.shape_meta,
            "{tag} pic shape_meta {entry_name}"
        );
        assert_eq!(
            a.special_source_kind, b.special_source_kind,
            "{tag} pic special_source_kind {entry_name}"
        );
        assert_eq!(
            a.free_deform, b.free_deform,
            "{tag} pic free_deform {entry_name}"
        );
        assert_eq!(a.video, b.video, "{tag} pic video {entry_name}");
    }
}

fn assert_redecoded_chara_matches(
    a: &NativeChara,
    b: &NativeChara,
    same_version: bool,
    tag: &str,
    entry_name: &str,
) {
    assert_eq!(a.active_route, b.active_route, "{tag} route {entry_name}");
    assert_eq!(
        a.saved_page_route, b.saved_page_route,
        "{tag} saved route {entry_name}"
    );
    assert_eq!(
        a.forced_route_active, b.forced_route_active,
        "{tag} forced {entry_name}"
    );
    if same_version {
        assert_eq!(a.auto_flash, b.auto_flash, "{tag} auto_flash {entry_name}");
        assert_eq!(
            a.opacity_offset, b.opacity_offset,
            "{tag} opacity_offset {entry_name}"
        );
        assert_eq!(
            a.opacity_offset_tween, b.opacity_offset_tween,
            "{tag} opacity_offset_tween {entry_name}"
        );
        assert_eq!(
            a.overlay_graphics, b.overlay_graphics,
            "{tag} overlay_graphics {entry_name}"
        );
        assert_eq!(
            a.forced_cell, b.forced_cell,
            "{tag} forced_cell {entry_name}"
        );
        assert_eq!(a.masked, b.masked, "{tag} masked {entry_name}");
        assert_eq!(
            (a.offset_x, a.offset_y),
            (b.offset_x, b.offset_y),
            "{tag} offset {entry_name}"
        );
        assert_eq!(
            a.force_walk_anim, b.force_walk_anim,
            "{tag} force_walk_anim {entry_name}"
        );
        assert_eq!(
            a.attached_pictures, b.attached_pictures,
            "{tag} attached_pictures {entry_name}"
        );
        assert_eq!(
            a.shadow_graphic, b.shadow_graphic,
            "{tag} shadow_graphic {entry_name}"
        );
        assert_eq!(a.flash, b.flash, "{tag} flash {entry_name}");
        assert_eq!(a.shake, b.shake, "{tag} shake {entry_name}");
    }
}

fn assert_same_version_fields(
    decoded: &DecodedNativeSav,
    redecoded: &DecodedNativeSav,
    tag: &str,
    entry_name: &str,
) {
    assert_eq!(
        redecoded.media.screen_filters, decoded.media.screen_filters,
        "{tag} screen_filters {entry_name}"
    );
    assert_eq!(
        redecoded.media.input_policy, decoded.media.input_policy,
        "{tag} input_policy {entry_name}"
    );
    assert_eq!(
        redecoded.media.bgm, decoded.media.bgm,
        "{tag} bgm {entry_name}"
    );
    assert_eq!(
        redecoded.media.bgs, decoded.media.bgs,
        "{tag} bgs {entry_name}"
    );
    assert_eq!(
        redecoded.media.map_draw_enabled, decoded.media.map_draw_enabled,
        "{tag} map_draw_enabled {entry_name}"
    );
    assert_eq!(
        redecoded.media.bgm_sdb_index, decoded.media.bgm_sdb_index,
        "{tag} bgm_sdb_index {entry_name}"
    );
    assert_eq!(
        redecoded.media.scroll_lock_mask, decoded.media.scroll_lock_mask,
        "{tag} scroll_lock_mask {entry_name}"
    );
    assert_eq!(
        redecoded.map.extra_words, decoded.map.extra_words,
        "{tag} extra_words {entry_name}"
    );
    assert_eq!(
        redecoded.map.events, decoded.map.events,
        "{tag} map events {entry_name}"
    );
    for slot in [26, 27, 30, 31, 60, 62, 63, 64, 65, 67] {
        assert_eq!(
            redecoded.world.systems.string(slot),
            decoded.world.systems.string(slot),
            "{tag} SysS[{slot}] {entry_name}"
        );
    }
    for slot in [52, 53, 54, 55, 56, 57, 93, 94, 99, 139, 146, 150] {
        assert_eq!(
            redecoded.world.systems.number(slot),
            decoded.world.systems.number(slot),
            "{tag} Sys[{slot}] {entry_name}"
        );
    }
}

fn assert_redecoded_matches(
    decoded: &DecodedNativeSav,
    redecoded: &DecodedNativeSav,
    tag: &str,
    entry_name: &str,
) {
    assert_eq!(
        redecoded.map.map_id, decoded.map.map_id,
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.map.camera_pos, decoded.map.camera_pos,
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.map.tile_flags, decoded.map.tile_flags,
        "{tag} tile_flags {entry_name}"
    );
    assert_eq!(
        redecoded.media.screen_tone, decoded.media.screen_tone,
        "{tag} screen_tone {entry_name}"
    );
    assert_eq!(
        redecoded.media.key_assigns, decoded.media.key_assigns,
        "{tag} key_assigns {entry_name}"
    );
    let same_version = redecoded.save_version == decoded.save_version;
    if same_version {
        assert_same_version_fields(decoded, redecoded, tag, entry_name);
    }
    assert_eq!(
        redecoded.hero.hero.half_pos, decoded.hero.hero.half_pos,
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.map.events.len(),
        decoded.map.events.len(),
        "{tag} {entry_name}"
    );
    for (a, b) in redecoded.map.events.iter().zip(decoded.map.events.iter()) {
        assert_redecoded_chara_matches(a, b, same_version, tag, entry_name);
    }
    assert_redecoded_chara_matches(
        &redecoded.hero.hero,
        &decoded.hero.hero,
        same_version,
        tag,
        entry_name,
    );
    assert_eq!(
        redecoded.pictures.len(),
        decoded.pictures.len(),
        "{tag} {entry_name}"
    );
    for (a, b) in redecoded.pictures.iter().zip(decoded.pictures.iter()) {
        assert_redecoded_picture_matches(a, b, same_version, tag, entry_name);
    }
    assert_eq!(
        redecoded.screen_mask_ops.len(),
        decoded.screen_mask_ops.len(),
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.world.globals.numbers, decoded.world.globals.numbers,
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.world.commons.numbers, decoded.world.commons.numbers,
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.world.xy_arrays_num, decoded.world.xy_arrays_num,
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.world.xy_arrays_str, decoded.world.xy_arrays_str,
        "{tag} {entry_name}"
    );
    assert_eq!(
        redecoded.world.databases.export_mutable_native_tables(),
        decoded.world.databases.export_mutable_native_tables(),
        "{tag} cdb {entry_name}"
    );
    assert_eq!(redecoded.replay, decoded.replay, "{tag} {entry_name}");
}

fn verify_corpus_sav_entry(zip_path: &Path, entry_name: &str, raw: &[u8], index: usize) {
    let orig_mode = raw[8];
    let orig_utf8 = raw[6] == 0x55;
    let decoded = decode_native_sav(raw, &DatabaseBank::default()).unwrap_or_else(|| {
        panic!(
            "failed to decode real .sav {}::{}",
            zip_path.display(),
            entry_name
        )
    });

    let mut seed = [0u8; 20];
    seed.copy_from_slice(&raw[..20]);
    for (tag, opts) in [
        (
            "original_fmt",
            NativeSavExportOptions {
                save_version: decoded.save_version,
                encryption_mode: orig_mode,
                is_utf8: orig_utf8,
                text_encoding: TextEncoding::Auto,
                header_seed: seed,
                ..NativeSavExportOptions::default()
            },
        ),
        ("modern_sver158_mode03", NativeSavExportOptions::default()),
    ] {
        let reencoded = encode_native_sav(&decoded, &opts).unwrap_or_else(|e| {
            panic!(
                "encode ({tag}) failed for {}::{}: {e}",
                zip_path.display(),
                entry_name
            )
        });
        let redecoded =
            decode_native_sav(&reencoded, &DatabaseBank::default()).unwrap_or_else(|| {
                panic!(
                    "re-decode ({tag}) failed for {}::{}",
                    zip_path.display(),
                    entry_name
                )
            });
        assert_redecoded_matches(&decoded, &redecoded, tag, entry_name);
    }

    let route_count = decoded
        .map
        .events
        .iter()
        .filter(|e| !e.active_route.is_empty())
        .count()
        + usize::from(!decoded.hero.hero.active_route.is_empty());
    assert!(
        route_count <= decoded.map.events.len() + 1,
        "route count sanity check for entry {index} ({entry_name})"
    );
}

#[test]
#[ignore = "requires local WOLF game corpus (set WOLF_CORPUS_DIR=<dir1[:dir2...]>)"]
fn real_corpus_native_sav_parse_and_bidirectional_reencode_verification() {
    let raw_dirs = std::env::var_os("WOLF_CORPUS_DIR").expect(
        "set WOLF_CORPUS_DIR=<corpus-dir> (or path-separated dirs) to run ignored native .sav corpus verification",
    );
    let mut zips = Vec::new();
    for root_path in std::env::split_paths(&raw_dirs) {
        assert!(
            root_path.is_dir(),
            "corpus root does not exist: {}",
            root_path.display()
        );
        collect_zip_paths(&root_path, &mut zips);
    }
    zips.sort();

    let mut seen_hashes = BTreeSet::new();
    let mut tested = 0usize;
    for zip_path in zips {
        for (entry_name, raw) in read_zip_sav_entries(&zip_path) {
            if decrypt_native_sav(&raw).is_none() || !seen_hashes.insert(fingerprint(&raw)) {
                continue;
            }
            verify_corpus_sav_entry(&zip_path, &entry_name, &raw, tested);
            tested += 1;
        }
    }
    assert!(
        tested >= 17,
        "expected >= 17 unique real .sav files in corpus, found {tested}"
    );
}
