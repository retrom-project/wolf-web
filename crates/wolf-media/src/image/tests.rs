use super::*;

fn sample_image() -> RgbaImage {
    RgbaImage::new(
        4,
        3,
        vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128, 16, 32, 48, 255, 64,
            80, 96, 200, 112, 128, 144, 64, 160, 176, 192, 0, 255, 255, 255, 255, 0, 0, 0, 255,
            123, 45, 67, 255, 89, 10, 200, 255,
        ],
    )
    .unwrap()
}

#[test]
fn png_roundtrip_and_truncation_rejected() {
    let img = sample_image();
    let encoded = encode_png(&img).unwrap();
    assert_eq!(detect_image_format(&encoded), Some(ImageFormat::Png));
    let decoded = decode_image(&encoded).unwrap();
    assert_eq!(decoded, img);

    for cut in [0, 4, 8, 16, encoded.len() / 2, encoded.len() - 1] {
        assert!(
            decode_image(&encoded[..cut]).is_err(),
            "truncated PNG at {cut} should fail"
        );
    }
}

#[test]
fn jpeg_roundtrip_matches_dimensions_and_solid_color() {
    let mut solid = RgbaImage::blank(16, 16).unwrap();
    for y in 0..16 {
        for x in 0..16 {
            solid.set_pixel(x, y, [40, 180, 90, 255]);
        }
    }
    let encoded = encode_jpeg(&solid, 95).unwrap();
    assert_eq!(detect_image_format(&encoded), Some(ImageFormat::Jpeg));
    let decoded = decode_image(&encoded).unwrap();
    assert_eq!(decoded.dimensions(), (16, 16));
    for px in decoded.as_bytes().as_chunks::<4>().0 {
        assert!((i16::from(px[0]) - 40).abs() <= 4);
        assert!((i16::from(px[1]) - 180).abs() <= 4);
        assert!((i16::from(px[2]) - 90).abs() <= 4);
        assert_eq!(px[3], 255);
    }
}

#[test]
fn bmp_roundtrip() {
    let img = sample_image();
    let encoded = img.encode_bmp().unwrap();
    assert_eq!(detect_image_format(&encoded), Some(ImageFormat::Bmp));
    let decoded = decode_image(&encoded).unwrap();
    assert_eq!(decoded.dimensions(), img.dimensions());
    assert_eq!(decoded.pixels, img.pixels);
}

#[test]
fn tga_roundtrip_with_and_without_v2_footer() {
    let img = sample_image();
    let encoded = img.encode_tga().unwrap();
    assert_eq!(detect_image_format(&encoded), Some(ImageFormat::Tga));
    let decoded = decode_image(&encoded).unwrap();
    assert_eq!(decoded, img);

    // Also test TGA 1.0 (strip 26-byte TGA 2.0 footer if present).
    if encoded.len() >= 26 && &encoded[encoded.len() - 18..] == b"TRUEVISION-XFILE.\0" {
        let v1 = &encoded[..encoded.len() - 26];
        assert_eq!(detect_image_format(v1), Some(ImageFormat::Tga));
        let decoded_v1 = decode_image(v1).unwrap();
        assert_eq!(decoded_v1, img);
    }
}

#[test]
fn dimension_and_pixel_limits_are_enforced() {
    assert!(matches!(
        validate_dimensions(0, 10),
        Err(MediaError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        validate_dimensions(10, 0),
        Err(MediaError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        validate_dimensions(MAX_IMAGE_WIDTH + 1, 1),
        Err(MediaError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        validate_dimensions(1, MAX_IMAGE_HEIGHT + 1),
        Err(MediaError::InvalidDimensions { .. })
    ));
    // Tall tileset sheets (e.g. 320x14640), wide anim strips (12800x960), and large
    // high-resolution backdrops (5760x3840 = 22.1M px) are all accepted within 32M px.
    assert_eq!(validate_dimensions(320, 14_640).unwrap(), 320 * 14_640 * 4);
    assert_eq!(validate_dimensions(12_800, 960).unwrap(), 12_800 * 960 * 4);
    assert_eq!(
        validate_dimensions(5_760, 3_840).unwrap(),
        5_760 * 3_840 * 4
    );
    // 8000 * 4000 = 32_000_000 is allowed (128_000_000 <= 128 MiB)
    assert_eq!(validate_dimensions(8000, 4000).unwrap(), 128_000_000);
    // 8001 * 4000 = 32_004_000 > 32_000_000
    assert!(matches!(
        validate_dimensions(8001, 4000),
        Err(MediaError::PixelLimitExceeded { .. })
    ));

    // End-to-end PNG encode/decode roundtrip above the old 8192px edge ceiling.
    let mut tall = RgbaImage::blank(4, 10_000).unwrap();
    tall.set_pixel(2, 9_999, [12, 34, 56, 255]);
    let tall_png = encode_png(&tall).unwrap();
    let decoded_tall = decode_image(&tall_png).unwrap();
    assert_eq!(decoded_tall.dimensions(), (4, 10_000));
    assert_eq!(decoded_tall.pixel(2, 9_999), Some([12, 34, 56, 255]));

    // Reject oversized BMP header before pixel allocation.
    let mut fake_bmp = vec![0u8; 54];
    fake_bmp[0..2].copy_from_slice(b"BM");
    fake_bmp[2..6].copy_from_slice(&(54u32).to_le_bytes());
    fake_bmp[10..14].copy_from_slice(&(54u32).to_le_bytes());
    fake_bmp[14..18].copy_from_slice(&(40u32).to_le_bytes());
    fake_bmp[18..22].copy_from_slice(&((MAX_IMAGE_WIDTH + 1) as i32).to_le_bytes());
    fake_bmp[22..26].copy_from_slice(&(4i32).to_le_bytes());
    fake_bmp[26..28].copy_from_slice(&(1u16).to_le_bytes());
    fake_bmp[28..30].copy_from_slice(&(32u16).to_le_bytes());
    assert!(decode_image(&fake_bmp).is_err());
}

#[test]
fn unrecognized_signature_is_rejected() {
    assert_eq!(detect_image_format(b"not an image"), None);
    assert!(matches!(
        decode_image(b"not an image"),
        Err(MediaError::UnsupportedImageFormat)
    ));
}

#[test]
fn gif_roundtrip_transparency_and_limits() {
    // 4x2 image with opaque primary colors and transparent pixels.
    let mut img = RgbaImage::blank(4, 2).unwrap();
    img.set_pixel(0, 0, [255, 0, 0, 255]);
    img.set_pixel(1, 0, [0, 255, 0, 255]);
    img.set_pixel(2, 0, [0, 0, 255, 255]);
    img.set_pixel(3, 0, [0, 0, 0, 0]);
    img.set_pixel(0, 1, [255, 255, 255, 255]);
    img.set_pixel(1, 1, [0, 0, 0, 255]);
    img.set_pixel(2, 1, [255, 0, 0, 255]);
    img.set_pixel(3, 1, [0, 0, 0, 0]);

    let encoded = img.encode_gif().unwrap();
    assert_eq!(detect_image_format(&encoded), Some(ImageFormat::Gif));
    let decoded = decode_image(&encoded).unwrap();
    assert_eq!(decoded.dimensions(), (4, 2));
    assert_eq!(decoded.pixel(0, 0), Some([255, 0, 0, 255]));
    assert_eq!(decoded.pixel(1, 0), Some([0, 255, 0, 255]));
    assert_eq!(decoded.pixel(2, 0), Some([0, 0, 255, 255]));
    assert_eq!(decoded.pixel(3, 0).unwrap()[3], 0);

    // GIF87a signature detection + rejection of oversized GIF dimensions before alloc.
    let mut oversized_gif = b"GIF87a".to_vec();
    oversized_gif.extend_from_slice(&((MAX_IMAGE_WIDTH + 1) as u16).to_le_bytes());
    oversized_gif.extend_from_slice(&4u16.to_le_bytes());
    oversized_gif.extend_from_slice(&[0x00, 0x00, 0x00, 0x3B]);
    assert_eq!(detect_image_format(&oversized_gif), Some(ImageFormat::Gif));
    assert!(decode_image(&oversized_gif).is_err());

    // Truncated GIF fails cleanly.
    assert!(decode_image(&encoded[..10]).is_err());
}

#[test]
fn probe_image_dimensions_matches_decode_across_formats_and_enforces_limits() {
    let mut img = RgbaImage::blank(7, 5).unwrap();
    img.set_pixel(0, 0, [10, 20, 30, 255]);
    img.set_pixel(6, 4, [200, 150, 100, 128]);

    let png = encode_png(&img).unwrap();
    let jpg = encode_jpeg(&img, 85).unwrap();
    let bmp = img.encode_bmp().unwrap();
    let gif = img.encode_gif().unwrap();
    let tga = img.encode_tga().unwrap();

    for (label, bytes) in [
        ("png", png.as_slice()),
        ("jpg", jpg.as_slice()),
        ("bmp", bmp.as_slice()),
        ("gif", gif.as_slice()),
        ("tga", tga.as_slice()),
    ] {
        assert_eq!(
            probe_image_dimensions(bytes).unwrap(),
            [7, 5],
            "probe_image_dimensions mismatch for {label}"
        );
    }

    // Truncated PNG (missing IEND) is rejected by chunk-framing validation.
    assert!(probe_image_dimensions(&png[..png.len() - 4]).is_err());
    // Unrecognized signature is rejected.
    assert!(matches!(
        probe_image_dimensions(b"not an image"),
        Err(MediaError::UnsupportedImageFormat)
    ));
    // Oversized GIF dimensions rejected before allocation.
    let mut oversized_gif = b"GIF87a".to_vec();
    oversized_gif.extend_from_slice(&((MAX_IMAGE_WIDTH + 1) as u16).to_le_bytes());
    oversized_gif.extend_from_slice(&4u16.to_le_bytes());
    oversized_gif.extend_from_slice(&[0x00, 0x00, 0x00, 0x3B]);
    assert!(probe_image_dimensions(&oversized_gif).is_err());
}
