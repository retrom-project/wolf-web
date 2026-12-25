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
