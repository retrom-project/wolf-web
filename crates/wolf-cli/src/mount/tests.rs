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
