use std::collections::BTreeSet;
use std::sync::Arc;

use wolf_data::{ParseOptions, TextEncoding, parse_game, parse_map};
use wolf_media::{FontBank, FontSelector, TextStyle, decode_audio_with_hint};
use wolf_ogv::{DecodeVideoResult, OgvPlayer};
use wolf_vfs::{ArchiveOptions, DxaArchive, MemorySource};

use super::font::lookup_ttc_glyph_id;
use super::native_sav::SYNTH_NATIVE_SAV_STRINGS;
use super::*;
use crate::audit::{FontAuditSummary, audit_font_bytes};

#[test]
fn synth_ttc_loads_all_four_faces_and_passes_rule1_font_metrics_audit() {
    let ttc = build_synth_multi_face_ttc();
    assert_eq!(&ttc[0..4], b"ttcf");

    let mut bank = FontBank::new();
    let ids = bank
        .register_font_bytes(ttc.clone())
        .expect("register 4-face synth TTC");
    assert_eq!(ids.len(), 4);
    assert_eq!(bank.face_count(), 4);

    for (idx, (&id, &family)) in ids.iter().zip(SYNTH_TTC_FAMILIES.iter()).enumerate() {
        assert_eq!(bank.find_family(family), Some(id));
        let rast = bank
            .rasterize_text(
                "A 総合",
                FontSelector::Id(id),
                TextStyle::new(20, [255, 255, 255]),
            )
            .expect("rasterize glyph");
        assert!(
            rast.image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "face {idx} ({family}) failed to render visible pixels"
        );
    }

    let mut audit = FontAuditSummary::default();
    audit_font_bytes(&mut audit, "synth", "Data/Font/SynthQuad.ttc", ttc);
    assert_eq!(audit.faces_scanned, 4);
    assert_eq!(audit.healthy_faces, 4);
    assert!(
        !audit.has_failures(),
        "synth TTC failed Rule 1 font metrics audit: {audit:?}"
    );
}

#[test]
fn synth_dxa_v8_huffman_kb12_streams_wav_and_decodes_ogv() {
    let wav = build_wav_bgm(2);
    assert!(
        wav.len() > usize::from(SYNTH_DXA_HUFFMAN_KB) * 1024 * 2,
        "WAV must exceed 2 * huffman_kb * 1024 to exercise segmented edge-Huffman streaming"
    );
    let archive_bytes = build_dxa_v8_huffman(
        &[
            DxaInputMember {
                dir_name: b"BGM",
                file_name: b"stream_theme.wav",
                payload: &wav,
            },
            DxaInputMember {
                dir_name: b"Movie",
                file_name: b"test_clip.ogv",
                payload: SYNTH_OGV_BYTES,
            },
        ],
        SYNTH_DXA_HUFFMAN_KB,
    );
    assert_eq!(&archive_bytes[0..4], b"DX\x08\x00");
    assert_eq!(archive_bytes[48], SYNTH_DXA_HUFFMAN_KB);

    let arch = DxaArchive::open(
        Arc::new(MemorySource::new(archive_bytes)),
        &ArchiveOptions::default(),
    )
    .expect("open synthetic DXA v8 archive");
    assert_eq!(arch.len(), 2);

    // 1. Streaming read via `open_source` (DxaEdgeHuffmanSource) matches WAV byte-for-byte.
    let wav_src = arch
        .open_source("BGM/stream_theme.wav")
        .expect("open streaming WAV source");
    assert_eq!(wav_src.len(), wav.len() as u64);
    let mut streamed = vec![0u8; wav.len()];
    wav_src
        .read_exact_at(0, &mut streamed)
        .expect("read streaming WAV");
    assert_eq!(streamed, wav);

    // Verify WAV decodes cleanly to audible non-silent stereo PCM.
    let clip = decode_audio_with_hint(&streamed, Some("wav")).expect("decode synth WAV");
    assert_eq!(clip.sample_rate, 22_050);
    assert!(clip.frame_count() >= 44_100);
    let peak = clip.samples.iter().fold(0.0f32, |a, &s| a.max(s.abs()));
    assert!(peak > 0.1, "expected audible WAV peak > 0.1, got {peak}");

    // 2. Full-Huffman `.ogv` member roundtrips and decodes video frames via `wolf-ogv`.
    let ogv_out = arch
        .read_bytes("Movie/test_clip.ogv")
        .expect("read synthetic OGV from DXA");
    assert_eq!(ogv_out, SYNTH_OGV_BYTES);

    let mut player = OgvPlayer::open(ogv_out).expect("init wolf-ogv player");
    let meta = player.metadata();
    assert!(meta.width > 0 && meta.height > 0);
    assert!(meta.has_audio);
    let status = player.decode_video_frame(false).expect("decode OGV frame");
    assert_eq!(status, DecodeVideoResult::DecodedFrame);
    assert_eq!(
        player.rgba_frame().len(),
        (meta.width as usize) * (meta.height as usize) * 4
    );
}

#[test]
fn synth_game_entries_are_byte_exact_deterministic() {
    let opts = SynthGameOptions { bgm_seconds: 1 };
    let first = build_synth_game_entries(&opts).expect("first build");
    let second = build_synth_game_entries(&opts).expect("second build");
    assert_eq!(first, second, "synth game generator must be deterministic");
}

#[test]
fn synth_ttc_maps_all_non_ascii_chars_used_in_synth_game() {
    let entries = build_synth_game_entries(&SynthGameOptions { bgm_seconds: 1 })
        .expect("build synth game entries");
    let parse_opts = ParseOptions {
        encoding: TextEncoding::Gbk,
        ..ParseOptions::default()
    };

    let mut non_ascii: BTreeSet<char> = BTreeSet::new();
    let mut collect = |s: &str| {
        for ch in s.chars() {
            if !ch.is_ascii() {
                non_ascii.insert(ch);
            }
        }
    };

    for (path, bytes) in &entries {
        if path == "Data/BasicData/Game.dat" {
            let cfg = parse_game(bytes, &parse_opts).expect("parse Game.dat");
            collect(cfg.title.as_str());
        } else if Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mps"))
        {
            let map = parse_map(bytes, &parse_opts)
                .unwrap_or_else(|e| panic!("parse {path} failed: {e}"))
                .value;
            for ev in &map.events {
                for page in &ev.pages {
                    for cmd in &page.commands {
                        for s in &cmd.strings {
                            collect(s.as_str());
                        }
                    }
                }
            }
        }
    }
    for s in SYNTH_NATIVE_SAV_STRINGS {
        collect(s);
    }

    // Sanity check: Map 2 Choice characters `'锁'` and `'定'` must be included.
    assert!(non_ascii.contains(&'锁') && non_ascii.contains(&'定'));

    let ttc = build_synth_multi_face_ttc();
    let mut bank = FontBank::new();
    let face_ids = bank
        .register_font_bytes(ttc.clone())
        .expect("register synth TTC");

    for &ch in &non_ascii {
        for face_idx in 0..SYNTH_TTC_FAMILIES.len() {
            let gid = lookup_ttc_glyph_id(&ttc, face_idx, ch);
            assert!(
                matches!(gid, Some(g) if g != 0),
                "char '{ch}' (U+{:04X}) missing or .notdef in face {face_idx}: {gid:?}",
                ch as u32
            );
        }
        let s = ch.to_string();
        let rast = bank
            .rasterize_text(
                &s,
                FontSelector::Id(face_ids[0]),
                TextStyle::new(20, [255, 255, 255]),
            )
            .unwrap_or_else(|e| panic!("rasterize '{ch}' failed: {e}"));
        assert!(
            rast.image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "char '{ch}' (U+{:04X}) rendered blank pixels",
            ch as u32
        );
    }
}
