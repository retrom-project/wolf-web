use super::*;
use wolf_vfs::MountPriority;

fn make_entry(path: &str, size: u64) -> VfsEntry {
    VfsEntry {
        path: path.to_owned(),
        size,
        mount_name: "test".to_owned(),
        priority: MountPriority::Loose,
        archive_profile: None,
    }
}

fn make_version(primary_hint: WolfVersionHint) -> WolfVersionInfo {
    WolfVersionInfo {
        primary_hint,
        profiles: Vec::new(),
        archive_count: 1,
        is_split_archive: false,
        has_game_ini: false,
        has_wolfx_files: false,
        total_entries: 0,
    }
}

fn assert_bucket(
    hint: WolfVersionHint,
    parsed: bool,
    is_utf8: bool,
    ver_word: Option<i16>,
    enc: TextEncoding,
    expected: GenerationBucket,
    expected_json: &str,
) {
    let got = classify_generation_bucket(hint, parsed, is_utf8, ver_word, enc);
    assert_eq!(
        got, expected,
        "mismatch for hint={hint:?} parsed={parsed} utf8={is_utf8} ver={ver_word:?} enc={enc:?}"
    );
    assert_eq!(serde_json::to_string(&got).unwrap(), expected_json);
    assert_eq!(format!("\"{got}\""), expected_json);
}

#[test]
fn classifies_all_six_generation_buckets_and_serializes_exact_names() {
    use GenerationBucket as B;
    use TextEncoding as E;
    use WolfVersionHint as H;

    assert_bucket(
        H::Pro,
        true,
        true,
        Some(358),
        E::Utf8,
        B::G5ProChaCha,
        "\"G5-ProChaCha\"",
    );
    assert_bucket(
        H::ChaCha20,
        true,
        true,
        Some(360),
        E::Utf8,
        B::G5ProChaCha,
        "\"G5-ProChaCha\"",
    );
    assert_bucket(
        H::V3_31,
        true,
        true,
        Some(331),
        E::Utf8,
        B::G4WolfCrypt35,
        "\"G4-WolfCrypt35\"",
    );
    assert_bucket(
        H::V3_50,
        true,
        true,
        Some(350),
        E::Utf8,
        B::G4WolfCrypt35,
        "\"G4-WolfCrypt35\"",
    );
    assert_bucket(
        H::V3_00,
        true,
        true,
        Some(300),
        E::Utf8,
        B::G3Early3x,
        "\"G3-Early3x\"",
    );
    assert_bucket(
        H::V3_14,
        true,
        true,
        Some(314),
        E::Utf8,
        B::G3Early3x,
        "\"G3-Early3x\"",
    );
    assert_bucket(
        H::Loose,
        true,
        true,
        None,
        E::Utf8,
        B::G3Early3x,
        "\"G3-Early3x\"",
    );
    assert_bucket(
        H::Unencrypted,
        true,
        false,
        Some(300),
        E::Cp932,
        B::G3Early3x,
        "\"G3-Early3x\"",
    );
    assert_bucket(
        H::V2_20,
        true,
        false,
        Some(220),
        E::Gbk,
        B::G2MultiCjk2x,
        "\"G2-MultiCJK2x\"",
    );
    assert_bucket(
        H::V2_225,
        true,
        false,
        Some(225),
        E::Big5,
        B::G2MultiCjk2x,
        "\"G2-MultiCJK2x\"",
    );
    assert_bucket(
        H::Loose,
        true,
        false,
        Some(220),
        E::Cp1252,
        B::G2MultiCjk2x,
        "\"G2-MultiCJK2x\"",
    );
    assert_bucket(
        H::V2_01,
        true,
        false,
        Some(201),
        E::Cp932,
        B::G1Classic2x,
        "\"G1-Classic2x\"",
    );
    assert_bucket(
        H::V2_10,
        true,
        false,
        None,
        E::Auto,
        B::G1Classic2x,
        "\"G1-Classic2x\"",
    );
    assert_bucket(
        H::Loose,
        true,
        false,
        Some(220),
        E::Cp932,
        B::G1Classic2x,
        "\"G1-Classic2x\"",
    );
    assert_bucket(
        H::Loose,
        false,
        false,
        None,
        E::Auto,
        B::Unknown,
        "\"Unknown\"",
    );
    assert_bucket(
        H::Unknown,
        false,
        false,
        None,
        E::Auto,
        B::Unknown,
        "\"Unknown\"",
    );
}

#[test]
fn media_summary_and_heavy_media_threshold_boundary() {
    // 1. Exact 2 MiB OGV (not strictly greater) + no MIDI -> has_heavy_media == false.
    let entries_at_limit = vec![
        make_entry("Movie/Intro.OGV", HEAVY_OGV_THRESHOLD_BYTES),
        make_entry("Font/Main.TTF.WOLFX", 120_000),
        make_entry("Font/Sub.otf.wolfx", 80_000),
        make_entry("Font/CJK.ttc.wolfx", 900_000),
        make_entry("Save/SaveData01.SAV", 4_096),
        make_entry("Data/Save/System.sav", 1_024),
        make_entry("Picture/not_a_save.sav", 512),
    ];
    let fp_at_limit = compute_game_fingerprint(
        &make_version(WolfVersionHint::V3_50),
        &entries_at_limit,
        true,
        true,
        Some(350),
        TextEncoding::Utf8,
    );
    assert_eq!(
        fp_at_limit.generation_bucket,
        GenerationBucket::G4WolfCrypt35
    );
    assert!(!fp_at_limit.has_heavy_media);
    assert_eq!(fp_at_limit.media_summary.ogv_count, 1);
    assert_eq!(
        fp_at_limit.media_summary.max_ogv_bytes,
        HEAVY_OGV_THRESHOLD_BYTES
    );
    assert!(!fp_at_limit.media_summary.has_midi);
    assert_eq!(fp_at_limit.media_summary.wolfx_font_count, 3);
    assert_eq!(fp_at_limit.media_summary.prebundled_native_sav_count, 2);

    // 2. 2 MiB + 1 byte OGV -> has_heavy_media == true.
    let entries_over_limit = vec![
        make_entry("Movie/Small.ogv", 1024),
        make_entry("Movie/Big.ogv", HEAVY_OGV_THRESHOLD_BYTES + 1),
    ];
    let fp_over = compute_game_fingerprint(
        &make_version(WolfVersionHint::Pro),
        &entries_over_limit,
        true,
        true,
        Some(358),
        TextEncoding::Utf8,
    );
    assert!(fp_over.has_heavy_media);
    assert_eq!(fp_over.media_summary.ogv_count, 2);
    assert_eq!(
        fp_over.media_summary.max_ogv_bytes,
        HEAVY_OGV_THRESHOLD_BYTES + 1
    );

    // 3. MIDI (.mid or .MIDI) alone -> has_heavy_media == true.
    let entries_midi = vec![make_entry("BGM/Town.MIDI", 12_345)];
    let fp_midi = compute_game_fingerprint(
        &make_version(WolfVersionHint::V2_10),
        &entries_midi,
        true,
        false,
        Some(210),
        TextEncoding::Cp932,
    );
    assert_eq!(fp_midi.generation_bucket, GenerationBucket::G1Classic2x);
    assert!(fp_midi.has_heavy_media);
    assert!(fp_midi.media_summary.has_midi);
}
