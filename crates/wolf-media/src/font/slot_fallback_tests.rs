use super::*;

#[test]
fn unbound_secondary_font_slot_resolves_to_os_fallback_not_slot0() {
    let ttc = tests::build_synthetic_ttc(&[
        ("Hachi Maru Pop Regular", 'A'),
        ("Secondary Decorative", 'B'),
        ("System Gothic Fallback", 'C'),
    ]);

    let mut bank = FontBank::new();
    let ids = bank.register_font_bytes(ttc).unwrap();
    let (hachi, decorative, gothic) = (ids[0], ids[1], ids[2]);

    // Mirror CLI autoload order: game fonts added to fallback chain first, OS `--font` last.
    bank.bind_slot(0, hachi).unwrap();
    bank.bind_slot(2, decorative).unwrap();
    bank.add_fallback(hachi).unwrap();
    bank.add_fallback(decorative).unwrap();
    bank.add_fallback(gothic).unwrap();

    // Slot 0 and explicitly bound Slot 2 resolve to their bound faces.
    assert_eq!(bank.resolve_font(FontSelector::Slot(0)), Some(hachi));
    assert_eq!(bank.resolve_font(FontSelector::Slot(2)), Some(decorative));
    // Unbound `\font[1]` (empty `Game.dat` `fallback_fonts[0]`) resolves to OS Gothic, NOT slot 0!
    assert_eq!(bank.resolve_font(FontSelector::Slot(1)), Some(gothic));
    assert_eq!(bank.resolve_font(FontSelector::Slot(3)), Some(gothic));
    // Default selector still resolves to Slot 0 (primary game font).
    assert_eq!(bank.resolve_font(FontSelector::Default), Some(hachi));

    // Explicit `set_system_fallback` takes precedence even if another unbound face precedes it.
    let extra = bank
        .register_font_bytes(tests::build_synthetic_ttc(&[("Explicit OS Gothic", 'D')]))
        .unwrap()[0];
    bank.set_system_fallback(extra).unwrap();
    assert_eq!(bank.system_fallback_font(), Some(extra));
    assert_eq!(bank.resolve_font(FontSelector::Slot(1)), Some(extra));
    assert_eq!(bank.resolve_font(FontSelector::Slot(0)), Some(hachi));

    // Single-font bank without a separate fallback still falls back safely to slot 0.
    let mut single = FontBank::new();
    let only = single
        .register_font_bytes(tests::build_synthetic_ttc(&[("Only Font", 'Z')]))
        .unwrap()[0];
    single.bind_slot(0, only).unwrap();
    assert_eq!(single.resolve_font(FontSelector::Slot(1)), Some(only));
}

#[test]
fn retain_faces_evicts_vfs_fonts_and_remaps_host_bindings_and_aliases() {
    let host_overlay = tests::build_synthetic_ttc(&[("Host Overlay", 'A')]);
    let vfs_game_font = tests::build_synthetic_ttc(&[("Shared Game Family", 'B')]);
    let host_fallback =
        tests::build_synthetic_ttc(&[("Host Fallback", 'C'), ("Shared Game Family", 'D')]);

    let mut bank = FontBank::new();
    let overlay_id = bank.register_font_bytes(host_overlay).unwrap()[0];
    bank.bind_slot(0, overlay_id).unwrap();
    bank.add_fallback(overlay_id).unwrap();

    let vfs_id = bank.register_font_bytes(vfs_game_font).unwrap()[0];
    bank.bind_slot(1, vfs_id).unwrap();
    bank.add_fallback(vfs_id).unwrap();
    bank.register_family_alias_if_absent("game_font.ttf", vfs_id)
        .unwrap();

    let fb_ids = bank.register_font_bytes(host_fallback).unwrap();
    let (fb_primary, fb_shadowed) = (fb_ids[0], fb_ids[1]);
    bank.add_fallback(fb_primary).unwrap();
    bank.add_fallback(fb_shadowed).unwrap();
    bank.set_system_fallback(fb_primary).unwrap();

    // Populate glyph cache before retention.
    let _ = bank
        .rasterize_text("AB", FontSelector::Slot(0), TextStyle::new(16, [255; 3]))
        .unwrap();
    assert!(bank.cache_stats().entries > 0);
    // VFS face initially shadowed "Shared Game Family".
    assert_eq!(bank.find_family("Shared Game Family"), Some(vfs_id));
    assert_eq!(bank.find_family("game_font.ttf"), Some(vfs_id));

    // Evict only the VFS face while keeping interleaved host faces intact.
    bank.retain_faces(|id| id != vfs_id);

    assert_eq!(bank.face_count(), 3);
    assert_eq!(bank.cache_stats().entries, 0);
    // Host overlay stays at FontId(0) and keeps slot 0.
    assert_eq!(bank.slot_font(0), Some(FontId(0)));
    // Slot 1 pointed to evicted VFS face -> dropped.
    assert_eq!(bank.slot_font(1), None);
    // Host fallback faces compacted from FontId(2..=3) -> FontId(1..=2).
    assert_eq!(bank.system_fallback_font(), Some(FontId(1)));
    assert_eq!(bank.find_family("Host Fallback"), Some(FontId(1)));
    // Previously shadowed family name recovers to surviving host face; VFS alias disappears.
    assert_eq!(bank.find_family("Shared Game Family"), Some(FontId(2)));
    assert_eq!(bank.find_family("game_font.ttf"), None);

    // `unbind_slot` clears an explicit slot binding without removing the underlying face.
    bank.unbind_slot(0);
    assert_eq!(bank.slot_font(0), None);
    assert_eq!(bank.face_count(), 3);
}
