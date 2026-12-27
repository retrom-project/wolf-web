use std::sync::Arc;

use super::*;
use crate::engine::{EngineConfig, WolfEngine};
use crate::host::{InMemorySaveStore, SaveStore};
use crate::native_sav::import_tests::{TestAssets, setup_two_map_engine};
use crate::native_sav::{NativeSavExportOptions, export_snapshot_to_native_sav};
use crate::save::SaveSlotRef;
use crate::world::{VarContext, WorldState};
use wolf_data::TextEncoding;

fn build_rthk(flags: u32, by_text: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(TEXT_HOOK_MAGIC);
    out.extend_from_slice(&TEXT_HOOK_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    for section in [&[][..], &[][..], by_text] {
        out.extend_from_slice(&(section.len() as u32).to_le_bytes());
        for &(k, v) in section {
            out.extend_from_slice(&(k.len() as u32).to_le_bytes());
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v.as_bytes());
        }
    }
    out
}

fn hook_from_by_text(by_text: &[(&str, &str)]) -> Arc<TextHook> {
    Arc::new(TextHook::parse(&build_rthk(TEXT_HOOK_FLAG_FONT_PRIORITY, by_text)).unwrap())
}

#[test]
fn pad_button_labels_unchanged_without_hook_or_with_inactive_hook() {
    let mut world = WorldState::new();
    world.apply_native_boot_sys_defaults([640, 480], 32);
    assert_eq!(world.systems.string(1), "Z");
    assert_eq!(world.systems.string(2), "X");
    assert_eq!(world.systems.string(3), "C");
    assert_eq!(world.systems.string(4), "ボタン1");
    assert_eq!(world.systems.string(5), "ボタン2");
    assert_eq!(world.systems.string(6), "ボタン3");

    world.write_system_number(55, 308).unwrap();
    assert_eq!(world.systems.string(4), "ボタン8");
    world.write_system_number(55, 320).unwrap();
    assert_eq!(world.systems.string(4), "ボタン20");

    // Empty / inactive hook (font_priority flag only, zero entries) keeps CP932 defaults.
    let empty_hook = hook_from_by_text(&[]);
    assert!(!empty_hook.is_active());
    world.set_text_hook(Some(empty_hook));
    assert_eq!(world.systems.string(4), "ボタン20");
    assert_eq!(world.systems.string(5), "ボタン2");
    assert_eq!(world.systems.string(6), "ボタン3");
}

#[test]
fn pad_button_labels_exact_then_stem_then_ascii_fallback() {
    // 1. Exact `"ボタン1"` overrides stem `"ボタン"`, while other buttons use stem.
    let hook = hook_from_by_text(&[("ボタン1", "确认键1"), ("ボタン", "按钮")]);
    assert_eq!(
        hook.resolve_pad_button_label(301, false).as_deref(),
        Some("确认键1")
    );
    assert_eq!(
        hook.resolve_pad_button_label(302, false).as_deref(),
        Some("按钮2")
    );
    assert_eq!(
        hook.resolve_pad_button_label(320, false).as_deref(),
        Some("按钮20")
    );
    assert_eq!(hook.resolve_pad_button_label(300, false), None);
    assert_eq!(hook.resolve_pad_button_label(321, false), None);

    // 2. Locale-agnostic stem works for any target language (e.g. Korean, Traditional Chinese).
    let ko_hook = hook_from_by_text(&[("ボタン", "버튼")]);
    assert_eq!(
        ko_hook.resolve_pad_button_label(301, false).as_deref(),
        Some("버튼1")
    );
    let tw_hook = hook_from_by_text(&[("ボタン", " 按鈕 ")]);
    assert_eq!(
        tw_hook.resolve_pad_button_label(308, false).as_deref(),
        Some("按鈕8")
    );

    // 3. Active hook without `"ボタン<N>"` or `"ボタン"` falls back to native non-JP `"Button N"`.
    let dialogue_only_hook = hook_from_by_text(&[("こんにちは", "你好")]);
    assert_eq!(
        dialogue_only_hook
            .resolve_pad_button_label(301, false)
            .as_deref(),
        Some("Button 1")
    );
    assert_eq!(
        dialogue_only_hook
            .resolve_pad_button_label(308, false)
            .as_deref(),
        Some("Button 8")
    );

    // 4. Identity mapping `"ボタン" -> "ボタン"` must not leak Japanese; falls back to `"Button N"`.
    let identity_hook = hook_from_by_text(&[("ボタン", "ボタン")]);
    assert_eq!(
        identity_hook
            .resolve_pad_button_label(304, false)
            .as_deref(),
        Some("Button 4")
    );
}

#[test]
fn pad_button_labels_ascii_ui_mode_respects_override_and_fallback() {
    let hook_override = hook_from_by_text(&[("Button 1", "A键"), ("ボタン", "按钮")]);
    assert_eq!(
        hook_override.resolve_pad_button_label(301, true).as_deref(),
        Some("A键")
    );
    assert_eq!(
        hook_override.resolve_pad_button_label(302, true).as_deref(),
        Some("Button 2")
    );
}

#[test]
fn set_text_hook_refreshes_post_boot_sys_s4_to_s6_and_dynamic_rebinds() {
    let mut world = WorldState::new();
    world.apply_native_boot_sys_defaults([640, 480], 32);
    assert_eq!(world.systems.string(4), "ボタン1");
    assert_eq!(world.systems.string(5), "ボタン2");
    assert_eq!(world.systems.string(6), "ボタン3");

    // Mount hook AFTER boot defaults (matching host_bridge::boot_engine mount order).
    let hook = hook_from_by_text(&[("ボタン", "按钮")]);
    world.set_text_hook(Some(hook));
    assert_eq!(world.systems.string(4), "按钮1");
    assert_eq!(world.systems.string(5), "按钮2");
    assert_eq!(world.systems.string(6), "按钮3");

    // Dynamic Sys[55..=57] rebind & collision swap keep localized labels.
    world.write_system_number(55, 302).unwrap();
    assert_eq!(world.systems.number(55), 302);
    assert_eq!(world.systems.number(56), 301);
    assert_eq!(world.systems.string(4), "按钮2");
    assert_eq!(world.systems.string(5), "按钮1");

    // Keyboard labels (SysS[1..=3]) stay clean ASCII/arrow labels under active hook.
    world.write_system_number(52, 157).unwrap(); // DIK 57 = SPACE
    world.write_system_number(53, 128).unwrap(); // DIK 28 = Enter
    world.write_system_number(54, 300).unwrap(); // DIK 200 = ↑
    assert_eq!(world.systems.string(1), "SPACE");
    assert_eq!(world.systems.string(2), "Enter");
    assert_eq!(world.systems.string(3), "↑");

    // Simulates HEROS CE#517 [561..577]: set Sys[52]/Sys[55], copy SysS[1]/SysS[4], expand.
    let ctx = VarContext {
        common_event: Some(517),
        ..VarContext::default()
    };
    world.write_system_number(52, 144).unwrap(); // Z
    world.write_system_number(55, 308).unwrap(); // Pad button 8
    world
        .commons
        .set_string(517 * 100 + 8, world.systems.string(1).to_owned())
        .unwrap();
    world
        .commons
        .set_string(517 * 100 + 7, world.systems.string(4).to_owned())
        .unwrap();
    assert_eq!(
        world.expand_text("/\\cself[8]/\\cself[7]", ctx).unwrap(),
        "/Z/按钮8"
    );

    // Clearing hook symmetrically restores native CP932 labels.
    world.set_text_hook(None);
    assert_eq!(world.systems.string(4), "ボタン8");
    assert_eq!(world.systems.string(5), "ボタン1");
    assert_eq!(world.systems.string(6), "ボタン3");
}

#[test]
fn engine_boot_snapshot_restore_and_reset_to_title_refresh_pad_labels() {
    let mut assets = TestAssets::new();
    let _ = setup_two_map_engine(&mut assets);
    let mut saves = InMemorySaveStore::new();
    let cfg = EngineConfig {
        text_encoding: TextEncoding::Cp932,
        ..EngineConfig::default()
    };
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, cfg).unwrap();
    assert!(!engine.world.ascii_ui_labels);
    assert_eq!(engine.world.systems.string(4), "ボタン1");
    assert_eq!(engine.world.systems.string(5), "ボタン2");
    assert_eq!(engine.world.systems.string(6), "ボタン3");

    // Capture a pre-hook snapshot AND a PC native `.sav` containing Japanese `"ボタン1..3"`.
    let pre_hook_snap = engine.create_snapshot();
    let native_sav_bytes =
        export_snapshot_to_native_sav(&pre_hook_snap, &NativeSavExportOptions::default()).unwrap();
    saves.write_slot(1, &native_sav_bytes).unwrap();

    // Post-boot mount (matching host_bridge::lifecycle::boot_engine) immediately refreshes SysS[4..=6].
    let hook = hook_from_by_text(&[("ボタン", "按钮")]);
    engine.set_text_hook(Some(hook));
    assert_eq!(engine.world.systems.string(4), "按钮1");
    assert_eq!(engine.world.systems.string(5), "按钮2");
    assert_eq!(engine.world.systems.string(6), "按钮3");

    // Restoring an old Japanese snapshot while hook is active refreshes SysS[4..=6].
    engine.restore_snapshot(pre_hook_snap).unwrap();
    assert_eq!(engine.world.systems.string(4), "按钮1");
    assert_eq!(engine.world.systems.string(5), "按钮2");
    assert_eq!(engine.world.systems.string(6), "按钮3");

    // Importing a PC native `.sav` while hook is active refreshes SysS[4..=6].
    engine
        .load_from_save_slot_with_assets(&saves, &SaveSlotRef::Numbered(1), &mut assets)
        .unwrap();
    assert_eq!(engine.world.systems.string(4), "按钮1");
    assert_eq!(engine.world.systems.string(5), "按钮2");
    assert_eq!(engine.world.systems.string(6), "按钮3");

    // `reset_to_title` preserves hook and refreshes fresh boot SysS[4..=6].
    engine.reset_to_title(&mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.systems.string(4), "按钮1");
    assert_eq!(engine.world.systems.string(5), "按钮2");
    assert_eq!(engine.world.systems.string(6), "按钮3");
}
