use super::*;

#[test]
fn issue43_lazy_file_source_reads_on_demand_without_holding_fd() {
    let dir = TempDirGuard::new("lazy-test").unwrap();
    let file_path = dir.path().join("sample.bin");
    fs::write(&file_path, b"0123456789abcdef").unwrap();

    let src = LazyFileSource::from_path_with_len(file_path, 16);
    assert_eq!(src.len(), 16);
    let mut buf = [0u8; 6];
    src.read_exact_at(4, &mut buf).unwrap();
    assert_eq!(&buf, b"456789");
    assert!(src.read_exact_at(14, &mut buf).is_err());
}

#[test]
fn is_game_directory_matches_all_eight_markers_case_insensitively() {
    let root = TempDirGuard::new("markers-test").unwrap();
    let cases = [
        ("m1_data_wolf", "dAtA.WoLf"),
        ("m2_basic_wolf", "dAtA/BaSiCdAtA.wOlF"),
        ("m3_split_wolf", "DATA/bgm.WOLF"),
        ("m4_data_basic_game_dat", "dAtA/bAsIcDaTa/GaMe.DaT"),
        ("m5_basic_game_dat", "BASICDATA/game.DAT"),
        ("m6_root_game_dat", "GAME.DAT"),
        ("m7_game_exe", "gAmE.eXe"),
        ("m8_game_pro_exe", "gamePRO.EXE"),
    ];

    for (dir_name, rel_marker) in cases {
        let dir = root.path().join(dir_name);
        let full = dir.join(rel_marker);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, b"marker").unwrap();
        assert!(
            is_game_directory(&dir),
            "expected {dir_name} ({rel_marker}) to be detected as a game directory"
        );
    }

    // Non-game directories (empty, random txt, or only Data/README.txt) must return false.
    let non_game = root.path().join("not_a_game");
    fs::create_dir_all(non_game.join("Data")).unwrap();
    fs::write(non_game.join("Data/readme.txt"), b"hello").unwrap();
    assert!(!is_game_directory(&non_game));
    assert!(!is_game_directory(&non_game.join("Data/readme.txt")));
}

#[test]
fn discover_corpus_targets_handles_zip_root_mixed_and_recursive_stop_descent() {
    let root = TempDirGuard::new("discover-test").unwrap();

    // 1. Single ZIP file root.
    let single_zip = root.path().join("alpha.ZIP");
    fs::write(&single_zip, b"zip-stub").unwrap();
    assert_eq!(
        discover_corpus_targets(&single_zip, false).unwrap(),
        vec![single_zip.clone()]
    );

    // 2. Single unpacked game root directory (contains a nested dummy dir that must NOT be returned).
    let unpacked_root = root.path().join("beta_unpacked");
    fs::create_dir_all(unpacked_root.join("Data/BasicData")).unwrap();
    fs::write(unpacked_root.join("Data/BasicData/Game.dat"), b"dat").unwrap();
    fs::create_dir_all(unpacked_root.join("ExtraBackup")).unwrap();
    fs::write(unpacked_root.join("ExtraBackup/Game.exe"), b"nested-exe").unwrap();
    assert_eq!(
        discover_corpus_targets(&unpacked_root, true).unwrap(),
        vec![unpacked_root.clone()]
    );

    // 3. Nested category folder containing a ZIP and an unpacked game dir (plus a nested dir inside it).
    let nested_zip = root.path().join("category_c/gamma.zip");
    fs::create_dir_all(nested_zip.parent().unwrap()).unwrap();
    fs::write(&nested_zip, b"zip-stub").unwrap();

    let nested_game = root.path().join("category_c/sub/delta_game");
    fs::create_dir_all(nested_game.join("Data")).unwrap();
    fs::write(nested_game.join("Data/MapData.wolf"), b"wolf").unwrap();
    // Nested inner game marker inside `delta_game` must NOT be emitted when descending recursively.
    let inner_inside_game = nested_game.join("BackupCopy");
    fs::create_dir_all(&inner_inside_game).unwrap();
    fs::write(inner_inside_game.join("GamePro.exe"), b"inner").unwrap();

    // 4. Plain non-game folder and non-zip file must be ignored.
    let docs_dir = root.path().join("docs_only");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(docs_dir.join("notes.txt"), b"notes").unwrap();
    fs::write(root.path().join("README.md"), b"readme").unwrap();

    // Non-recursive scan sees only direct `.zip` + direct unpacked game directories, sorted.
    let flat = discover_corpus_targets(root.path(), false).unwrap();
    assert_eq!(flat, vec![single_zip.clone(), unpacked_root.clone()]);

    // Recursive scan descends into `category_c/` and `category_c/sub/`, but stops at `beta_unpacked`
    // and `delta_game` without descending into their children.
    let rec = discover_corpus_targets(root.path(), true).unwrap();
    assert_eq!(
        rec,
        vec![single_zip, unpacked_root, nested_zip, nested_game]
    );
}

#[cfg(unix)]
#[test]
fn discover_corpus_targets_skips_symlinks() {
    use std::os::unix::fs::symlink;

    let root = TempDirGuard::new("discover-symlink").unwrap();
    let real_game = root.path().join("real_game");
    fs::create_dir_all(&real_game).unwrap();
    fs::write(real_game.join("Data.wolf"), b"wolf").unwrap();

    let link_dir = root.path().join("linked_game");
    symlink(&real_game, &link_dir).unwrap();

    let targets = discover_corpus_targets(root.path(), true).unwrap();
    assert_eq!(targets, vec![real_game]);
}
