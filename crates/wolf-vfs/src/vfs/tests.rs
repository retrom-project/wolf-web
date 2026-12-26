use super::*;

#[test]
fn overlay_precedence_and_data_prefix_aliasing() {
    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes(
        "BasicData/Game.dat",
        b"archive-ver".as_slice(),
        "Data.wolf",
        MountPriority::Archive,
    )
    .unwrap();
    vfs.mount_loose_bytes(
        "Data/BasicData/Game.dat",
        b"loose-ver".as_slice(),
        "loose",
        MountPriority::Loose,
    )
    .unwrap();
    // Loose beats Archive regardless of whether caller uses `Data/` prefix or not!
    assert_eq!(vfs.read_bytes("BasicData/Game.dat").unwrap(), b"loose-ver");
    assert_eq!(
        vfs.read_bytes("Data/BasicData/Game.dat").unwrap(),
        b"loose-ver"
    );
    assert_eq!(vfs.read_bytes(r"BASICDATA\game.dat").unwrap(), b"loose-ver");

    // PatchOverlay beats Loose!
    vfs.mount_loose_bytes(
        "BasicData/Game.dat",
        b"patch-ver".as_slice(),
        "zh-patch",
        MountPriority::PatchOverlay,
    )
    .unwrap();
    assert_eq!(vfs.read_bytes("BasicData/Game.dat").unwrap(), b"patch-ver");
    assert_eq!(
        vfs.read_bytes("Data/BasicData/Game.dat").unwrap(),
        b"patch-ver"
    );

    // Deduplicated listing returns single effective entry
    let listed = vfs.list("BasicData");
    assert_eq!(listed.len(), 1);
    assert_eq!(vfs.list("Data/BasicData").len(), 1);
}

#[test]
fn unicode_nfc_case_insensitive_lookup() {
    let mut vfs = WolfVfs::new();
    // NFD decomposed 'é' (e + combining acute) mounted; NFC precomposed queried
    vfs.mount_loose_bytes(
        "Picture/Cafe\u{0301}.PNG",
        b"png-bytes".as_slice(),
        "loose",
        MountPriority::Loose,
    )
    .unwrap();
    assert!(vfs.exists("picture/caf\u{00e9}.png"));
    assert_eq!(
        vfs.read_bytes("Data/picture/CAF\u{00c9}.png").unwrap(),
        b"png-bytes"
    );
}

#[test]
fn unwraps_single_nested_wrapper_folder_only() {
    let mut vfs = WolfVfs::new();
    let entries = vec![
        (
            "MyGame/Game.ini".to_owned(),
            Arc::new(MemorySource::new(b"[Game]".as_slice())) as Arc<dyn RandomAccessSource>,
        ),
        (
            "MyGame/Data/Font.ttf".to_owned(),
            Arc::new(MemorySource::new(b"font".as_slice())) as Arc<dyn RandomAccessSource>,
        ),
    ];
    vfs.mount_package_sources(entries).unwrap();
    assert!(vfs.exists("Game.ini"));
    assert!(vfs.exists("Data/Font.ttf"));
    assert!(vfs.exists("Font.ttf"));
}

#[test]
fn skips_gamefile_wolf_as_key_container_and_extracts_pro_key() {
    // Synthetic `GameFile.wolf` (Pro ChaCha20 `0xF1` variant) + normal loose `Game.ini`.
    // Verifies `GameFile.wolf` is never treated as a DXA archive and populates `options`.
    let mut gf = vec![0u8; 128];
    gf[0] = 0xF1;
    let mut vfs = WolfVfs::new();
    let entries = vec![
        (
            "Data/GameFile.wolf".to_owned(),
            Arc::new(MemorySource::new(gf)) as Arc<dyn RandomAccessSource>,
        ),
        (
            "Game.ini".to_owned(),
            Arc::new(MemorySource::new(b"[Game]".as_slice())) as Arc<dyn RandomAccessSource>,
        ),
    ];
    vfs.mount_package_sources(entries).unwrap();
    assert!(vfs.options().chacha_key.is_some());
    assert!(vfs.exists("Game.ini"));
    assert!(!vfs.exists("Data/GameFile.wolf"));
}

#[test]
fn reports_loose_version_hint_when_no_archives_mounted() {
    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes(
        "BasicData/Game.dat",
        b"loose-game-dat".as_slice(),
        "loose",
        MountPriority::Loose,
    )
    .unwrap();
    let info = vfs.detect_wolf_version();
    assert_eq!(info.primary_hint, WolfVersionHint::Loose);
    assert_eq!(info.archive_count, 0);
    assert_eq!(info.total_entries, 1);

    let empty_vfs = WolfVfs::new();
    assert_eq!(
        empty_vfs.detect_wolf_version().primary_hint,
        WolfVersionHint::Unknown
    );
}

#[test]
fn mounts_split_data_wolf_archives_with_caller_supplied_custom_v8_key() {
    let custom_key = b"caller-supplied-custom-v8-key";
    let basic_arc = crate::dxa::tests::build_synthetic_key7_v8(b"basic-payload", custom_key);
    let bgm_arc = crate::dxa::tests::build_synthetic_key7_v8(b"bgm-payload", custom_key);
    let entries = vec![
        (
            "Data/BasicData.wolf".to_owned(),
            Arc::new(MemorySource::new(basic_arc)) as Arc<dyn RandomAccessSource>,
        ),
        (
            "Data/BGM.wolf".to_owned(),
            Arc::new(MemorySource::new(bgm_arc)) as Arc<dyn RandomAccessSource>,
        ),
    ];

    // Without custom key, mounting fails cleanly with an actionable key message.
    let mut default_vfs = WolfVfs::new();
    let err = default_vfs
        .mount_package_sources(entries.clone())
        .unwrap_err();
    assert!(
        err.to_string().contains("--dxa-key"),
        "unexpected error: {err}"
    );

    // With caller-supplied custom key via ArchiveOptions, split Data/*.wolf mounts cleanly.
    let opts = ArchiveOptions {
        extra_v8_key_strings: vec![("custom".to_owned(), custom_key.to_vec())],
        ..ArchiveOptions::default()
    };
    let mut keyed_vfs = WolfVfs::with_options(opts);
    keyed_vfs.mount_package_sources(entries).unwrap();
    let ver = keyed_vfs.detect_wolf_version();
    assert!(ver.is_split_archive);
    assert_eq!(ver.archive_count, 2);
    assert_eq!(
        keyed_vfs.read_bytes("BasicData/Test.bin").unwrap(),
        b"basic-payload"
    );
    assert_eq!(
        keyed_vfs.read_bytes("Data/BGM/Test.bin").unwrap(),
        b"bgm-payload"
    );
}

#[test]
fn mounts_split_data_wolf_archives_with_legacy_gamefile_data_key_container() {
    let derived_key = b"auto-gamefile-data-key";
    let mut gfd = vec![0x33u8; 17_726];
    gfd[..8].copy_from_slice(&[0xE5, 0xED, 0xA1, 0x9C, 0xBA, 0x5F, 0x9A, 0x63]);
    gfd[9] = derived_key.len() as u8;
    gfd[10..15].copy_from_slice(b"wolf\0");
    let step = (17_705usize - 1_000) / derived_key.len();
    for (i, &b) in derived_key.iter().enumerate() {
        gfd[20 + i * step] = b;
    }
    let mut rng = crate::crypto::MsvcRng::new(u32::from(gfd[4]));
    for byte in &mut gfd[10..17_725] {
        *byte ^= (rng.next_u15() >> 12) as u8;
    }
    gfd[17_725] = 0x91;

    let basic_arc = crate::dxa::tests::build_synthetic_key7_v8(b"owh-basic", derived_key);
    let bgm_arc = crate::dxa::tests::build_synthetic_key7_v8(b"owh-bgm", derived_key);
    let entries = vec![
        (
            "Data/GameFile.data".to_owned(),
            Arc::new(MemorySource::new(gfd)) as Arc<dyn RandomAccessSource>,
        ),
        (
            "Data/BasicData.wolf".to_owned(),
            Arc::new(MemorySource::new(basic_arc)) as Arc<dyn RandomAccessSource>,
        ),
        (
            "Data/BGM.wolf".to_owned(),
            Arc::new(MemorySource::new(bgm_arc)) as Arc<dyn RandomAccessSource>,
        ),
    ];

    let mut vfs = WolfVfs::new();
    vfs.mount_package_sources(entries).unwrap();
    assert!(!vfs.exists("Data/GameFile.data"));
    assert_eq!(vfs.read_bytes("BasicData/Test.bin").unwrap(), b"owh-basic");
    assert_eq!(vfs.read_bytes("BGM/Test.bin").unwrap(), b"owh-bgm");
}

#[test]
fn issue28_unwraps_nested_game_root_alongside_outer_launcher_exe() {
    let entries = vec![
        (
            "Gravity/Start.exe".to_owned(),
            Arc::new(MemorySource::new(b"launcher".to_vec())) as Arc<dyn RandomAccessSource>,
        ),
        (
            "Gravity/Gravity/Game.dat".to_owned(),
            Arc::new(MemorySource::new(b"game-dat".to_vec())) as Arc<dyn RandomAccessSource>,
        ),
        (
            "Gravity/Gravity/Data/BasicData/Game.dat".to_owned(),
            Arc::new(MemorySource::new(b"basic-game-dat".to_vec())) as Arc<dyn RandomAccessSource>,
        ),
        (
            "Gravity/Gravity/Data/MapData/Map000.mps".to_owned(),
            Arc::new(MemorySource::new(b"map0".to_vec())) as Arc<dyn RandomAccessSource>,
        ),
    ];

    let mut vfs = WolfVfs::new();
    vfs.mount_package_sources(entries).unwrap();
    assert_eq!(
        vfs.read_bytes("BasicData/Game.dat").unwrap(),
        b"basic-game-dat"
    );
    assert_eq!(vfs.read_bytes("MapData/Map000.mps").unwrap(), b"map0");
}

#[test]
fn resolve_falls_back_across_legacy_cjk_codepages_and_slash_normalized_trail_bytes() {
    let mut vfs = WolfVfs::new();
    vfs.mount_loose_source(
        "Data/MapChip/b_at滝.png",
        Arc::new(MemorySource::new(b"waterfall".to_vec())),
        "loose",
        MountPriority::Loose,
    )
    .unwrap();
    vfs.mount_loose_source(
        "Data/MapChip/d_t蔦2.png",
        Arc::new(MemorySource::new(b"ivy2".to_vec())),
        "loose",
        MountPriority::Loose,
    )
    .unwrap();

    // Exact match continues to work directly.
    assert_eq!(vfs.read_bytes("MapChip/b_at滝.png").unwrap(), b"waterfall");
    // GBK bytes `9c f6` (`滝`) misdecoded as CP932 (`戀`) resolve to the true entry.
    assert_eq!(vfs.read_bytes("MapChip/b_at戀.png").unwrap(), b"waterfall");
    // GBK bytes `ca 5c` (`蔦`) misdecoded as CP932 (`ﾊ\`) resolve both raw and slash-normalized.
    assert_eq!(vfs.read_bytes("MapChip/d_tﾊ\\2.png").unwrap(), b"ivy2");
    assert_eq!(vfs.read_bytes("MapChip/d_tﾊ/2.png").unwrap(), b"ivy2");
    // Truly missing non-ASCII paths still fail cleanly.
    assert!(!vfs.exists("MapChip/missing_戀.png"));
}

#[test]
fn decoded_bytes_counts_read_bytes_and_streaming_sources_without_double_counting() {
    let mut vfs = WolfVfs::new();
    let plain_payload = b"hello-streaming-asset-0123456789";
    let wolfx_plain = b"\x89PNG\r\n\x1a\ndecrypted-wolfx-streaming-payload";
    let wolfx_cipher = crate::wolfx::tests::encrypt_synthetic_wolfx(
        wolfx_plain,
        b"",
        [0x11, 0x22, 0x33, 0x44, 0x55],
        [0x03, 0x17, 0x29],
        [0x41, 0x67],
        crate::wolfx::DEFAULT_WOLFX_DATA_OFFSET,
    );

    vfs.mount_loose_bytes(
        "BasicData/Plain.bin",
        plain_payload.as_slice(),
        "loose",
        MountPriority::Loose,
    )
    .unwrap();
    vfs.mount_loose_bytes(
        "Picture/Enc.png.wolfx",
        wolfx_cipher,
        "loose",
        MountPriority::Loose,
    )
    .unwrap();

    assert_eq!(vfs.decoded_bytes(), 0);

    // 1. `read_bytes` increments by exact returned payload length.
    let read1 = vfs.read_bytes("BasicData/Plain.bin").unwrap();
    assert_eq!(read1, plain_payload);
    assert_eq!(vfs.decoded_bytes(), plain_payload.len() as u64);

    // 2. `open_source` increments only when caller reads through the returned source.
    let src = vfs.open_source("BasicData/Plain.bin").unwrap();
    assert_eq!(vfs.decoded_bytes(), plain_payload.len() as u64);
    let mut chunk = [0u8; 10];
    src.read_exact_at(4, &mut chunk).unwrap();
    assert_eq!(&chunk, &plain_payload[4..14]);
    let after_open_source = plain_payload.len() as u64 + 10;
    assert_eq!(vfs.decoded_bytes(), after_open_source);

    // 3. `open_wolfx_source` on a non-WOLFX asset must NOT count its internal 8-byte magic sniff.
    let plain_via_wolfx = vfs.open_wolfx_source("BasicData/Plain.bin", &[]).unwrap();
    assert_eq!(vfs.decoded_bytes(), after_open_source);
    let mut small = [0u8; 5];
    plain_via_wolfx.read_exact_at(0, &mut small).unwrap();
    assert_eq!(&small, &plain_payload[..5]);
    let after_plain_wolfx = after_open_source + 5;
    assert_eq!(vfs.decoded_bytes(), after_plain_wolfx);

    // 4. `open_wolfx_source` on a real WOLFX container must NOT count ciphertext pre-read,
    //    and must count only bytes read from the returned decrypted MemorySource.
    let dec_src = vfs.open_wolfx_source("Picture/Enc.png.wolfx", &[]).unwrap();
    assert_eq!(vfs.decoded_bytes(), after_plain_wolfx);
    let mut dec_buf = vec![0u8; wolfx_plain.len()];
    dec_src.read_exact_at(0, &mut dec_buf).unwrap();
    assert_eq!(dec_buf, wolfx_plain);
    assert_eq!(
        vfs.decoded_bytes(),
        after_plain_wolfx + wolfx_plain.len() as u64
    );
}
