use wolf_data::opcode_name;

/// Returns `"populated"`, `"zero_default_handled"`, or `"uninitialized"` for `Sys[idx]` in `wolf-core`.
pub fn classify_wolf_core_sys_var(idx: i32) -> &'static str {
    match idx {
        // Boot-initialized or runtime-updated by `wolf-core` (`engine.rs`, `world.rs`, `vm.rs`, `scene.rs`, `audio.rs`)
        0..=20
        | 22..=23
        | 25..=32
        | 35..=37
        | 39..=42
        | 49..=50
        | 52..=57
        | 59..=68
        | 71..=72
        | 74
        | 77..=85
        | 87..=91
        | 93..=98
        | 100..=102
        | 104..=105
        | 108
        | 110..=111
        | 113..=120
        | 125
        | 129..=132
        | 134..=136
        | 140..=141
        | 143
        | 146
        | 150
        | 155..=160
        | 163 => "populated",
        // Native `0` default and explicitly honored on read/write (`21` text drop shadow,
        // `34` char Y offset, `38` key-wait mouse/pad mask, `75` UTC clock mode, `99` active BGS
        // channel, `122` map smooth zoom, `123` one-shot sharp picture scale, `127` skip map tile
        // save), or browser-host desktop/offline no-op (`43..=48` HTTP DL, `112` test-play,
        // `137..=138`/`148` desktop window/DirectInput).
        21
        | 24
        | 33..=34
        | 38
        | 43..=48
        | 73
        | 75
        | 99
        | 112
        | 122..=123
        | 127
        | 137..=138
        | 148 => "zero_default_handled",
        _ => "uninitialized",
    }
}

/// Returns how `wolf-core` treats a script write to `Sys[idx]` (synced with `world.rs::write_system_number`,
/// `engine.rs`, `vm.rs`, `scene.rs`, `audio.rs`, `save.rs`, and WOLF 3.72 `sub_9CF060`):
/// - `"write_consumed"`: `wolf-core` reads the written value back and it affects runtime behavior
///   (UI coords, font size/weight `8`/`125`, writable frame counter `28`, play time `29..=30`,
///   char Y offset `34`, key-wait mask `38`, key bindings, fog/parallax, mouse `71..=72`, UTC/clock
///   `75`/`83`, audio pan/vol/pitch `93..=102`, camera `104..=105`, RNG `110`, map smooth zoom `122`,
///   map tile no-save `127`, gamepad POV/stick `134..=135`, smooth scale `140`, escape disable `150`).
/// - `"script_persistent"`: writable & persisted in `wolf-core` for script read-back matching native
///   WOLF 3.72 (`0` face ID, `25` save slot, `120` reset history; 0 native engine readers).
/// - `"desktop_noop"`: desktop/OS-only or host-layer echo slots stored/clamped in `world.rs`
///   without a core consumer (`136`, `137`, `138`, `146`, `148`, `163`).
/// - `"native_readonly"`: explicitly ignored in both native WOLF 3.72 `sub_9CF060` and
///   `world.rs::write_system_number` (`12, 13, 20, 24, 31, 32, 35, 39, 43..=47, 51, 69, 70,
///   76..=82, 84, 85, 108, 111..=119, 121, 143, 155..=160`).
/// - `"zero_default_handled"` / `"uninitialized"`: other slots matching [`classify_wolf_core_sys_var`].
pub fn classify_wolf_core_sys_var_write(idx: i32) -> &'static str {
    match idx {
        // Actively read back by `engine.rs`, `vm.rs`, `scene.rs`, `audio.rs`, `save.rs`, `world.rs`.
        1..=11
        | 14..=19
        | 21..=23
        | 26..=30
        | 34
        | 36..=38
        | 49..=50
        | 52..=57
        | 59..=68
        | 71..=75
        | 83
        | 87..=91
        | 93..=102
        | 104..=105
        | 110
        | 122..=123
        | 125
        | 127
        | 129..=132
        | 134..=135
        | 140
        | 150 => "write_consumed",
        // Writable script-persistent slots with 0 native engine readers in WOLF 3.72 (`sub_9CF060`).
        0 | 25 | 120 => "script_persistent",
        // Desktop/OS-only or host-layer echo slots (stored/clamped in `world.rs`, no core reader).
        136 | 137 | 138 | 146 | 148 | 163 => "desktop_noop",
        // Native read-only slots explicitly ignored in `world.rs::write_system_number` (`sub_9CF060`).
        12
        | 13
        | 20
        | 24
        | 31
        | 32
        | 35
        | 39
        | 43..=47
        | 51
        | 69
        | 70
        | 76..=82
        | 84
        | 85
        | 108
        | 111..=119
        | 121
        | 143
        | 155..=160 => "native_readonly",
        _ => classify_wolf_core_sys_var(idx),
    }
}

/// Returns `true` when a script write to `Sys[idx]` is read back and honored by `wolf-core`
/// (see [`classify_wolf_core_sys_var_write`]).
pub fn is_wolf_core_sys_var_write_consumed(idx: i32) -> bool {
    classify_wolf_core_sys_var_write(idx) == "write_consumed"
}

/// Returns `"populated"`, `"zero_default_handled"`, or `"uninitialized"` for `SysS[idx]` (`9_900_000+idx`) in `wolf-core`.
pub fn classify_wolf_core_sys_str(idx: i32) -> &'static str {
    match idx {
        // Boot-initialized or runtime-updated by `wolf-core` (`engine.rs`, `vm.rs`, `scene.rs`, `audio.rs`)
        1..=6
        | 10..=15
        | 20..=21
        | 25
        | 30..=31
        | 33..=34
        | 40..=49
        | 52
        | 54..=55
        | 60
        | 70..=71
        | 73
        | 76
        | 79..=80 => "populated",
        // Empty-string default and honored by `wolf-core` (`19` third-party runtime ID = `""` on
        // standard `Game.exe`, `26..=27` 101 message prefix/suffix, `62..=65` & `67` font slot
        // overrides 0..=4, `75` startup CLI args = `""`).
        19 | 26..=27 | 62..=65 | 67 | 75 => "zero_default_handled",
        _ => "uninitialized",
    }
}

/// Returns `true` when `Game.dat` `configuration[idx]` is consumed by `wolf-data` / `wolf-core`.
pub fn is_wolf_core_consumed_game_dat_config(idx: usize) -> bool {
    matches!(
        idx,
        0 | 1
            | 2
            | 4
            | 5
            | 7
            | 8
            | 9
            | 10
            | 11
            | 12
            | 14
            | 17
            | 18
            | 21
            | 32
            | 34
            | 35
            | 36
            | 37
            | 38
            | 39
            | 40
    )
}

/// Returns `true` when `Game.dat` `configuration[idx]` is binary-verified in WOLF 3.72 as a
/// Windows/desktop-only setting or unused/zero-xref slot (`wolf372_gap_spec.md` §6.1).
pub fn is_known_noop_game_dat_config(idx: usize) -> bool {
    matches!(idx, 3 | 6 | 13 | 15 | 16 | 19 | 20 | 22..=31 | 33 | 41 | 42)
}

/// Returns `true` when `trimmed` is a supported `op=150` `b0=0x30` generated window/shape tag
/// (including WOLF 3.5+ `<LINE-n>` #34 and composite `<SQUARE>FRAME<GRADX-000-999>` #40).
pub fn is_supported_generated_window_tag(trimmed: &str) -> bool {
    let upper = trimmed.to_ascii_uppercase();
    // Native WOLF 3.72 (`0x970f1b..0x97148c`) matches shape prefixes (`<SQUARE>`, `<LINE>`,
    // `<LINE-n>`, `<CIRCLE>`, `<TRI-UP/DOWN/LEFT/RIGHT>`) with optional `FRAME` and trailing tags.
    if upper.starts_with("<SQUARE>")
        || upper.starts_with("<CIRCLE>")
        || upper.starts_with("<TRI-UP>")
        || upper.starts_with("<TRI-DOWN>")
        || upper.starts_with("<TRI-LEFT>")
        || upper.starts_with("<TRI-RIGHT>")
        || upper.starts_with("<LINE>")
    {
        return true;
    }
    if let Some(after_line) = upper.strip_prefix("<LINE-") {
        let num_part = after_line.split('>').next().unwrap_or("");
        return !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit());
    }
    let b = upper.as_bytes();
    b.len() >= 15
        && matches!(&b[..7], b"<GRADX-" | b"<GRADY-")
        && b[10] == b'-'
        && b[14] == b'>'
        && [7, 8, 9, 11, 12, 13]
            .into_iter()
            .all(|i| b[i].is_ascii_digit())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WolfStringOperandClass {
    StringVar,
    Database(&'static str),
    Invalid,
}

pub(super) fn classify_wolf_string_operand(encoded: i32) -> WolfStringOperandClass {
    match encoded {
        // DatabaseAddress banks (matches `wolf_core::arithmetic::DatabaseAddress::decode`)
        1_000_000_000..=1_099_999_999 => WolfStringOperandClass::Database("UserDB"),
        1_100_000_000..=1_199_999_999 => WolfStringOperandClass::Database("ChangeDB"),
        1_300_000_000..=1_399_999_999 => WolfStringOperandClass::Database("SysDB"),
        // StringVarAddress banks (matches `wolf_core::arithmetic::decode_string_address`)
        _ if (matches!(encoded, 1_600_000..=1_699_999 | 15_000_000..=15_999_999)
            && (5..=9).contains(&(encoded % 100)))
            || matches!(encoded, 3_000_000..=3_999_999 | 9_900_000..=9_999_999)
            || ((9_100_000..=9_199_999).contains(&encoded) && encoded % 10 == 9) =>
        {
            WolfStringOperandClass::StringVar
        }
        _ => WolfStringOperandClass::Invalid,
    }
}

/// Returns `true` when `opcode` is directly executed by `wolf-core`'s VM dispatch (`vm.rs`).
pub fn is_wolf_core_handled_opcode(opcode: u32) -> bool {
    matches!(
        opcode,
        0 | 99
            | 101..=107
            | 111
            | 112
            | 121..=126
            | 130
            | 140
            | 141
            | 150
            | 151
            | 160..=162
            | 170..=180
            | 201
            | 202
            | 210..=213
            | 220..=222
            | 230
            | 231
            | 240..=242
            | 250..=252
            | 255..=257
            | 260
            | 270
            | 280
            | 281
            | 290
            | 300
            | 401
            | 402
            | 420
            | 421
            | 498
            | 499
            | 1002
            | 10001
    )
}

/// Returns `true` when `opcode` is an optional external/Pro extension opcode skipped in `vm.rs`.
pub fn is_wolf_core_optional_ext_opcode(opcode: u32) -> bool {
    matches!(opcode, 4 | 1000 | 1001)
}

/// Returns `true` when WOLF Pro `op=1000` submode (`args[0]`) is directly executed by `wolf-core`
/// (`0` = virtual JPEG screenshot, `1` = virtual mkdir, `2` = file copy, `3` = file delete,
/// `4` = virtual PNG screenshot, `5` = millisecond processing-stop wait, `9` = gamepad vibration).
pub fn is_wolf_core_handled_pro_1000_submode(submode: i32) -> bool {
    matches!(submode, 0 | 1 | 2 | 3 | 4 | 5 | 9)
}

/// Returns `true` when movement route sub-opcode `rc` is handled in `wolf-core::scene`.
pub fn is_wolf_core_handled_route_opcode(rc: u8) -> bool {
    matches!(rc, 0..=41 | 44..=62 | 159..=161)
}

/// Returns `true` when an `op=122` `<<...>>` special query tag is supported by `wolf-core::world`.
pub fn is_supported_122_special_query(query: &str) -> bool {
    query.starts_with("<<GET_FILE_EXIST>>")
        || query.starts_with("<<GET_DIRECTORY_EXIST>>")
        || query.starts_with("<<GET_MAPEV_FILENAME>>")
        || query.starts_with("<<GET_MAPEV_FILENAME_WITH_LAYER>>")
        || query.starts_with("<<GET_MAPEVENT_NAME_FROM_ID>>")
        || query.starts_with("<<GET_MAPEVENT_ID_FROM_NAME>>")
        || query.starts_with("<<SET_EVENT_NAME_ID=")
        || query.starts_with("<<GET_COMMONEVENT_ID_FROM_NAME>>")
        || query.starts_with("<<GET_COMMONEVENT_NAME_FROM_ID>>")
        || query.starts_with("<<GET_FILENAME_FROM_PICTURE>>")
        || query.starts_with("<<GET_TILE_FILENAME>>")
        || query.starts_with("<<GET_STRING_WIDTH_COUNT>>")
        || query.starts_with("<<GET_STRING_BYTE_COUNT>>")
        || query.starts_with("<<CUT_STRING_WIDTH_COUNT=")
        || query.starts_with("<<CUT_STRING_")
        || query.starts_with("<<CUT_LINE_STRING_")
        || query.starts_with("<<AUTO_RETURN_STRING_WIDTH_COUNT=")
        || query.starts_with("<<AUTO_RETURN_STRING_WIDTH_PX=")
        || query.starts_with("<<GET_ISNUMBER_")
        || query.starts_with("<<GET_TYPENUM_")
        || query.starts_with("<<GET_IMAGE_SIZE>>")
        || query.starts_with("<<GET_IMAGE_ARGB_X=")
        || query.starts_with("<<LOAD_IMAGE_TO_XY")
        || query.starts_with("<<SAVE_PNG_FROM_XY")
        || query.starts_with("<<MAKE_EVENT_X=")
        || query.starts_with("<<DELETE_EVENT_ID>>")
        || query == "<<GET_XY_LIST>>"
        || query == "<<GET_XYN_LIST>>"
        || query.starts_with("<<DATA_TO_XY/")
        || query == "<<DELETE_SAVE_CACHE>>"
        || query.starts_with("<<LOAD_CHECK_WOLFX_FILE>>")
        || query.starts_with("<<GET_SOUNDTIME>>")
        || (query.starts_with("<<FIND_PATH_DIR") && query.contains("SX="))
        || query.starts_with("<<XY_FIND_PATH_DIR")
        || query.starts_with("<<XY_MAKE_COSTMAP_DIR")
        || query == "<<GET_TITLE>>"
        || query == "<<GET_TITLE_PLUS>>"
        || query == "<<GET_MS_VOICE_PLAYING>>"
        || query == "<<GET_MS_VOICE_LIST>>"
        || query.starts_with("<<MS_VOICE_PLAY")
}

/// Returns `true` when an `op=122` `<<...>>` special query degrades cleanly in `Compat` mode
/// with a structured diagnostic instead of crashing the VM.
pub(super) fn is_compat_degraded_122_special_query(query: &str) -> bool {
    query.starts_with("<<MS_VOICE_STOP") || query.starts_with("<<FIND_PATH_DIR")
}

/// Returns `true` when an `op=290` Target=1 (Character Effect) submode `(flags >> 4) & 0xFFF`
/// is implemented in `wolf-core::scene` (including `0x34` = `0x341` actor-picture attach, #32).
pub fn is_wolf_core_handled_290_chara_submode(submode: u32) -> bool {
    matches!(submode, 0x00..=0x13 | 0x32 | 0x33 | 0x34)
}

/// Returns `true` when an `op=290` Target=2 (Map Effect) `flags` word is implemented in `wolf-core::scene`.
pub fn is_wolf_core_handled_290_map_flags(flags: u32) -> bool {
    matches!(
        flags,
        0x02 | 0xa2 | 0xb2 | 0xc2 | 0xd2 | 0x102 | 0x112 | 0x122
    )
}

/// Returns `true` when an `op=290` Target=0 (Picture Effect) `flags` word performs real work in
/// `wolf-core::picture::execute_picture_effect` (all 29 WOLF 3.72 modes `0x00..=0x1C0` step `0x10`,
/// including `0x0B0` local offset, `0x0F0`/`0x100` copy/move ID, `0x120..=0x140` video controls,
/// `0x180` color invert, and `0x1A0` level correction).
pub fn is_wolf_core_handled_290_pic_flags(flags: u32) -> bool {
    flags.trailing_zeros() >= 4 && (flags & !0xFF0) == 0 && ((flags >> 4) & 0xFF) <= 28
}

/// Returns `true` when an `op=290` Target=3 (Screen Mask) mode `(flags >> 4) & 0xFF` is implemented
/// in `wolf-core::picture::execute_screen_mask` (`0..=10`, including `9`=`0x93` & `10`=`0xA3` map
/// tile masking; `11..=15` are proven native no-ops in WOLF 3.72 Standard & Pro).
pub fn is_wolf_core_handled_290_mask_mode(mode: u32) -> bool {
    mode <= 10
}

/// Returns `true` when a literal `op=124` selector is implemented by `wolf-core` for `category`:
/// `0x1000` actor (`scene.query_actor_with_context` `0..=30`), `0x2000` tile/screen
/// (`scene.query_tile_124_ext` + `vm.rs` `(flags >> 16) & 0xFF` in `0..=30 | 150..=162`),
/// `0x2001` = `0x2000` 5-arg legacy form (`scene.query_tile_or_map` `0..=7`),
/// `0x3000` system (`vm.rs` `0..=35`, including real `5`/`6` BGM/BGS duration ms, `28` triggered
/// event ID, and `34`/`35` prev-frame timings), and `0x4000` picture (`vm.rs` `0..=37`).
pub fn is_wolf_core_handled_124_selector(category: u32, sel: i32) -> bool {
    match category {
        0x1000 => (0..=30).contains(&sel),
        0x2000 => matches!(sel, 0..=30 | 150..=162),
        0x2001 => (0..=7).contains(&sel),
        0x3000 => (0..=35).contains(&sel),
        0x4000 => (0..=37).contains(&sel),
        _ => false,
    }
}

/// Opcode display name for audit reports, extending `wolf_data::opcode_name` with obsolete
/// WOLF 1.x opcodes (`141` = `ObsoleteVoice1x`, clean no-op in `vm.rs`).
pub fn audit_opcode_name(opcode: u32) -> Option<&'static str> {
    match opcode {
        141 => Some("ObsoleteVoice1x"),
        _ => opcode_name(opcode),
    }
}

/// Splits a static string into its `<...>` tags (uppercase), returning tags in order.
pub(super) fn extract_angle_tags(text: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let after = &rest[start..];
        let Some(end) = after.find('>') else {
            tags.push(after.to_ascii_uppercase());
            break;
        };
        tags.push(after[..=end].to_ascii_uppercase());
        rest = &after[end + 1..];
    }
    tags
}

/// Returns `true` when a single `<TAG>` is recognized by `wolf-core::picture::parse_generated_window_spec`
/// (shape prefixes, `<FRAME>`, `<LINE-n>`, `<GRADX/Y-ddd-ddd>`).
pub(super) fn is_known_generated_window_tag(tag: &str) -> bool {
    matches!(
        tag,
        "<SQUARE>"
            | "<CIRCLE>"
            | "<TRI-UP>"
            | "<TRI-DOWN>"
            | "<TRI-LEFT>"
            | "<TRI-RIGHT>"
            | "<LINE>"
            | "<FRAME>"
    ) || tag
        .strip_prefix("<LINE-")
        .and_then(|s| s.strip_suffix('>'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        || (tag.len() == 15 && is_supported_generated_window_tag(tag))
}

/// Mirrors `wolf-core::picture::parse_cut_prefix`: returns `Some(remainder)` when `text` starts
/// with a well-formed `<CUT/X{x1}-{x2}/Y{y1}-{y2}>` prefix, `None` otherwise.
pub(super) fn strip_150_cut_prefix(text: &str) -> Option<&str> {
    let head = text.get(..6)?;
    if !head.eq_ignore_ascii_case("<CUT/X") {
        return None;
    }
    let gt = text.find('>')?;
    let body = &text[6..gt];
    let slash_y = body.to_ascii_uppercase().find("/Y")?;
    let parse_span = |part: &str| -> Option<()> {
        let dash = part.get(1..)?.find('-').map(|idx| idx + 1)?;
        part[..dash].trim().parse::<i32>().ok()?;
        part[dash + 1..].trim().parse::<i32>().ok()?;
        Some(())
    };
    parse_span(&body[..slash_y])?;
    parse_span(&body[slash_y + 2..])?;
    Some(&text[gt + 1..])
}

pub(super) fn extract_122_special_tag(query: &str) -> &str {
    if let Some(end) = query.find(">>") {
        &query[..end + 2]
    } else {
        let end = query.floor_char_boundary(query.len().min(28));
        &query[..end]
    }
}
