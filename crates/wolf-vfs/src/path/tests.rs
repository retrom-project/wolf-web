use super::*;

#[test]
fn normalizes_slashes_and_case_folding() {
    let p = normalize_path(r".\Picture\Title\BG_01.PNG").unwrap();
    assert_eq!(p, "Picture/Title/BG_01.PNG");
    assert_eq!(lookup_key(&p), "picture/title/bg_01.png");
    assert_eq!(
        strip_data_prefix("Data/BasicData/Game.dat"),
        "BasicData/Game.dat"
    );
    assert_eq!(
        strip_data_prefix("data/MapData/Map001.mps"),
        "MapData/Map001.mps"
    );
}

#[test]
fn rejects_traversal_and_control() {
    assert!(normalize_path("../Save/save1.sav").is_err());
    assert!(normalize_path("a/../b").is_err());
    assert!(normalize_path("/etc/passwd").is_err());
    assert!(normalize_path("a\0b").is_err());
}
