use super::*;

#[test]
fn input_state_key_and_pad_bits() {
    let mut input = InputState::default();
    assert!(!input.is_key_down(28));
    input.set_key(28, true);
    input.set_key(200, true);
    assert!(input.is_key_down(28));
    assert!(input.is_key_down(200));
    input.set_key(28, false);
    assert!(!input.is_key_down(28));

    input.set_pad_button(301, true);
    input.set_pad_button(315, true);
    assert!(input.is_pad_button_down(301));
    assert!(input.is_pad_button_down(315));
    assert!(!input.is_pad_button_down(302));
    assert!(!input.is_pad_button_down(320));
}

#[test]
fn in_memory_save_store_round_trip() {
    let mut store = InMemorySaveStore::new();
    assert_eq!(store.list_slots().unwrap(), Vec::<u32>::new());
    store.write_slot(3, b"slot3").unwrap();
    store.write_slot(1, b"slot1").unwrap();
    assert_eq!(store.list_slots().unwrap(), vec![1, 3]);
    assert_eq!(store.read_slot(1).unwrap().as_deref(), Some(&b"slot1"[..]));
    store.delete_slot(1).unwrap();
    assert_eq!(store.read_slot(1).unwrap(), None);
    store.write_named("CommonData.sav", b"common").unwrap();
    assert_eq!(
        store.read_named("CommonData.sav").unwrap().as_deref(),
        Some(&b"common"[..])
    );
}

#[test]
fn input_policy_bits_match_native_masks() {
    let mut policy = InputPolicy::default();
    // Bit 0x100 disables player only; bit 0x200 disables both logical & player.
    policy.update(0x100 | 0x10);
    assert_eq!(policy.logical_mask & 0x10, 0x10);
    assert_eq!(policy.player_mask & 0x10, 0);
    policy.update(0x200 | 0x20);
    assert_eq!(policy.logical_mask & 0x20, 0);
    assert_eq!(policy.player_mask & 0x20, 0);

    // 126 [754] (`0x2F2`): disables dirs (`0xF0`) + Cancel (`0x02`), keeping Confirm (`0x01`) + Sub (`0x04`)
    let mut p2 = InputPolicy::default();
    p2.update(0x2F2);
    assert_eq!(p2.effective_logical_buttons(0x07), 0x05); // Confirm + Sub preserved, Cancel masked
    assert!(!p2.logical_allows_direction(2));
    assert!(!p2.player_allows_direction(6));
    assert!(p2.player_allows_confirm());
}

#[test]
fn wave7_raw_126_device_key_disable_125_raw_simulate_and_legacy_serde() {
    let mut p = InputPolicy::default();
    assert!(p.is_key_enabled(50));
    assert!(p.mouse_enabled);
    assert!(p.pad_enabled);

    // Disable single keyboard key `150` (-> code 50) without touching other keys or logical/player masks.
    p.update_with_arg(0x1000_0100_u32 as i32, Some(150));
    assert!(!p.is_key_enabled(50));
    assert!(p.is_key_enabled(45));
    assert_eq!(p.logical_mask, 0xf7);
    assert_eq!(p.player_mask, 0xf7);

    // Re-enable single keyboard key `150`.
    p.update_with_arg(0x1000_0000_u32 as i32, Some(150));
    assert!(p.is_key_enabled(50));

    // Disable all keyboard keys (`arg1 = -1`), leaving mouse & pad intact.
    p.update_with_arg(0x1000_0100_u32 as i32, Some(-1));
    assert!(!p.is_key_enabled(13));
    assert!(!p.is_key_enabled(50));
    assert!(p.mouse_enabled);
    assert!(p.pad_enabled);

    // Disable mouse (`sub=1`), disable gamepad (`sub=2`), re-enable all 3 (`sub=3`).
    p.update_with_arg(0x1000_0101_u32 as i32, None);
    assert!(!p.mouse_enabled);
    p.update_with_arg(0x1000_0102_u32 as i32, None);
    assert!(!p.pad_enabled);
    p.update_with_arg(0x1000_0003_u32 as i32, None);
    assert!(p.is_key_enabled(50));
    assert!(p.mouse_enabled);
    assert!(p.pad_enabled);

    // Disable all 3 (`0x1000_0103`) must NOT corrupt basic `logical_mask`/`player_mask`!
    p.update_with_arg(0x1000_0103_u32 as i32, None);
    assert!(!p.is_key_enabled(42));
    assert!(!p.mouse_enabled);
    assert!(!p.pad_enabled);
    assert_eq!(p.logical_mask, 0xf7);
    assert_eq!(p.player_mask, 0xf7);

    // Raw `125` keycode simulation (`0x1000_0000`, `142` -> code 42) overrides physical/disabled state.
    p.simulate_with_arg(0x1000_0000_u32 as i32, Some(142));
    assert!(p.is_key_simulated(42));
    assert!(p.effective_key_down(false, 42));
    assert!(!p.effective_key_down(true, 43));

    // `#316` legacy checkpoint JSON without raw device/key fields deserializes cleanly.
    let legacy: InputPolicy =
        serde_json::from_str(r#"{"logical_mask":247,"player_mask":247,"simulated_buttons":0}"#)
            .unwrap();
    assert_eq!(legacy, InputPolicy::default());
}

#[test]
fn issue22_diagnostic_dedup_aggregates_repeated_entries_and_preserves_unique_items() {
    let mut vec_diags = Vec::new();
    for _ in 0..5 {
        push_diagnostic_dedup(
            &mut vec_diags,
            Diagnostic::new(
                DiagnosticSeverity::Warning,
                "UNSUPPORTED_OP",
                "repeated warning",
                Some("Common(1)@4".into()),
            ),
        );
    }
    assert_eq!(vec_diags.len(), 1);
    assert_eq!(vec_diags[0].count, 5);

    let mut deque = VecDeque::new();
    push_diagnostic_dedup_deque(
        &mut deque,
        Diagnostic::new(DiagnosticSeverity::Warning, "FIRST", "keep me", None),
        2,
    );
    for _ in 0..100 {
        push_diagnostic_dedup_deque(
            &mut deque,
            Diagnostic::new(
                DiagnosticSeverity::Warning,
                "FLOOD",
                "parallel ce loop",
                Some("Common(9)@1".into()),
            ),
            2,
        );
    }
    // Aggregating FLOOD in place must NOT evict FIRST even when cap == 2!
    assert_eq!(deque.len(), 2);
    assert_eq!(deque[0].code, "FIRST");
    assert_eq!(deque[0].count, 1);
    assert_eq!(deque[1].code, "FLOOD");
    assert_eq!(deque[1].count, 100);
}
