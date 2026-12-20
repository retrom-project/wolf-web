use super::*;

#[test]
fn parses_actions_mouse_and_samples_ticks() {
    let script = parse_input_script(
        "10:confirm:2,10:down:3,20:mouse:320:240:left:2,25:cancel:1,30:sub:2,35:key:0x1C:1",
    )
    .expect("parse script");
    assert_eq!(script.events.len(), 6);

    let mut last_ptr = None;
    let s9 = script.sample(9, &mut last_ptr);
    assert_eq!(s9.logical.buttons, 0);
    assert_eq!(s9.logical.directions[0], 0);

    let s10 = script.sample(10, &mut last_ptr);
    assert_eq!(s10.logical.buttons & 1, 1);
    assert!(s10.is_key_down(DIK_Z));
    assert_eq!(s10.logical.directions[0], 2);
    assert!(s10.is_key_down(DIK_DOWN));

    let s12 = script.sample(12, &mut last_ptr);
    assert_eq!(s12.logical.buttons, 0);
    assert_eq!(s12.logical.directions[0], 2);

    let s20 = script.sample(20, &mut last_ptr);
    assert_eq!(s20.pointer.position, [320.0, 240.0]);
    assert_eq!(s20.pointer.buttons, 1);
    assert!(s20.pointer.inside_viewport);

    let s22 = script.sample(22, &mut last_ptr);
    assert_eq!(s22.pointer.position, [320.0, 240.0]);
    assert_eq!(s22.pointer.buttons, 0);
    assert!(s22.pointer.inside_viewport);

    let s25 = script.sample(25, &mut last_ptr);
    assert_eq!(s25.logical.buttons & 2, 2);

    let s30 = script.sample(30, &mut last_ptr);
    assert_eq!(s30.logical.buttons & 4, 4);

    let s35 = script.sample(35, &mut last_ptr);
    assert!(s35.is_key_down(DIK_RETURN));
    assert_eq!(s35.logical.buttons & 1, 1);

    // Stateful sampler must not fire hold-repeat on tick 2, and should pulse at tick 20.
    let hold_script = parse_input_script("0:down:25,0:confirm:25").unwrap();
    let mut sampler = hold_script.sampler();
    for t in 0..25u64 {
        let s = sampler.sample_tick(t);
        let expected_repeat = t == 19; // 20th consecutive held tick (1-based)
        assert_eq!(
            s.logical.waiting_directions[0] != 0,
            expected_repeat,
            "tick {t}"
        );
        assert_eq!(
            (s.logical.button_repeat & 1) != 0,
            expected_repeat,
            "tick {t}"
        );
    }
}

#[test]
fn logical_directions_match_wolf_up_down_left_right_slots() {
    let script = parse_input_script("0:up:1,1:down:1,2:left:1,3:right:1,4:up:1,4:right:1")
        .expect("parse direction script");
    let mut sampler = script.sampler();

    // Tick 0: UP -> slot 2 (selector 3) = 8
    let s_up = sampler.sample_tick(0);
    assert_eq!(s_up.logical.directions, [8, 8, 8, 0, 0, 0, 8, 0]);

    // Tick 1: DOWN -> slot 3 (selector 4) = 2
    let s_down = sampler.sample_tick(1);
    assert_eq!(s_down.logical.directions, [2, 2, 0, 2, 0, 0, 2, 0]);

    // Tick 2: LEFT -> slot 4 (selector 5) = 4
    let s_left = sampler.sample_tick(2);
    assert_eq!(s_left.logical.directions, [4, 4, 0, 0, 4, 0, 0, 4]);

    // Tick 3: RIGHT -> slot 5 (selector 6) = 6
    let s_right = sampler.sample_tick(3);
    assert_eq!(s_right.logical.directions, [6, 6, 0, 0, 0, 6, 0, 6]);

    // Tick 4: UP + RIGHT -> dir4=8, dir8=9, up=8, right=6, vert=8, horiz=6
    let s_diag = sampler.sample_tick(4);
    assert_eq!(s_diag.logical.directions, [8, 9, 8, 0, 0, 6, 8, 6]);
}

#[test]
fn parses_dump_ticks_and_rejects_invalid() {
    let ticks = parse_dump_ticks("300, 60, 180, 60").expect("parse dump ticks");
    assert_eq!(ticks.into_iter().collect::<Vec<_>>(), vec![60, 180, 300]);
    assert!(parse_dump_ticks("0").is_err());
    assert!(parse_input_script("10:confirm:0").is_err());
    assert!(parse_input_script("10:bogus:2").is_err());
}

#[test]
fn issue_96_insert_and_numpad0_trigger_logical_cancel() {
    let script = parse_input_script("0:insert:1,1:num0:1,2:key:0xD3:1").expect("parse");
    let mut sampler = script.sampler();
    let s0 = sampler.sample_tick(0);
    assert_eq!(s0.logical.buttons & 0x02, 0x02, "Insert must set cancel");
    let s1 = sampler.sample_tick(1);
    assert_eq!(s1.logical.buttons & 0x02, 0x02, "Numpad0 must set cancel");
    let s2 = sampler.sample_tick(2);
    assert_eq!(
        s2.logical.buttons & 0x02,
        0,
        "Delete (0xD3) must NOT set cancel"
    );
}
