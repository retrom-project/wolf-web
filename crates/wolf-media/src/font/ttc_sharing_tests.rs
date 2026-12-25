use std::sync::Arc;

use super::*;

#[test]
fn ttc_collection_faces_share_single_arc_allocation_zero_copy() {
    let ttc = tests::build_synthetic_ttc(&[
        ("SharedSans Regular", 'A'),
        ("SharedSans Bold", 'B'),
        ("SharedSans Narrow", 'C'),
        ("SharedSans Display", 'D'),
    ]);

    let orig_ptr = ttc.as_ptr();
    let mut bank = FontBank::new();
    let ids = bank.register_font_bytes(ttc).expect("register 4-face ttc");
    assert_eq!(ids.len(), 4);

    let first_arc = bank.face_backing_arc(ids[0]).expect("face 0 arc");
    assert_eq!(
        first_arc.as_ptr(),
        orig_ptr,
        "register_font_bytes must move Vec<u8> into Arc<Vec<u8>> without copying bytes (1x peak)"
    );
    assert_eq!(
        Arc::strong_count(first_arc),
        4,
        "all 4 TTC faces must share one single Arc<Vec<u8>> backing buffer"
    );
    for &id in &ids[1..] {
        let arc = bank.face_backing_arc(id).expect("face arc");
        assert!(
            Arc::ptr_eq(first_arc, arc),
            "face {id:?} must point to identical backing Arc<[u8]>"
        );
    }

    // Verify every face independently resolves and rasterizes its own glyph & family name.
    for (idx, (&id, &(family, ch))) in ids
        .iter()
        .zip(
            [
                ("SharedSans Regular", 'A'),
                ("SharedSans Bold", 'B'),
                ("SharedSans Narrow", 'C'),
                ("SharedSans Display", 'D'),
            ]
            .iter(),
        )
        .enumerate()
    {
        assert_eq!(bank.find_family(family), Some(id));
        let rast = bank
            .rasterize_text(
                &ch.to_string(),
                FontSelector::Id(id),
                TextStyle::new(24, [255, 255, 255]),
            )
            .expect("rasterize ttc face glyph");
        assert!(
            rast.image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "face {idx} ({family}) failed to rasterize '{ch}'"
        );
    }
}
