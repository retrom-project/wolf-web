//! Structured data types representing decoded PC native WOLF RPG Editor 2.x/3.x `.sav`
//! sections (Sections 1..=8), verified against `GamePro.exe` serialization routines.

use super::reader::NativeSavPath;
use crate::host::InputPolicy;
use crate::picture::ScreenToneFlash;

/// Standard WOLF RPG Editor default key-assign words (`Sec 3 sver >= 101`, 6 × `i32`):
/// Decide (`144`, Pad A `16`), Cancel (`145`, Pad B `32`), Sub (`146`, Pad C `64`).
pub const DEFAULT_NATIVE_KEY_ASSIGNS: [i32; 6] = [144, 16, 145, 32, 146, 64];

/// Converts a DxLib gamepad button bitmask (`16 << (code - 301)` for `code in 301..=320`) from
/// Section 3 `key_assigns` back into a WOLF `Sys[55..=57]` button code (`301..=320`).
pub const fn pad_mask_to_sys_code(mask: i32) -> Option<i32> {
    if mask <= 0 {
        return None;
    }
    let u = mask as u32;
    if !u.is_power_of_two() {
        return None;
    }
    let bit = u.trailing_zeros();
    if bit >= 4 && bit <= 23 {
        Some(301 + (bit as i32 - 4))
    } else {
        None
    }
}

/// Converts a WOLF `Sys[55..=57]` gamepad button code (`301..=320`) into the DxLib bitmask stored
/// in Section 3 `key_assigns`, falling back to `fallback` when unset or out of range.
pub const fn sys_code_to_pad_mask(code: i32, fallback: i32) -> i32 {
    if code >= 301 && code <= 320 {
        16_i32 << (code - 301)
    } else {
        fallback
    }
}

/// One step inside a serialized native `CMoveRoute` (`0x574db0` / `0x575150`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRouteCommand {
    pub opcode: u8,
    pub args: Vec<i32>,
    /// Trailing raw string payload bytes (typically `[0x00]` in native WOLF `.mps`/`.sav`).
    pub raw_tail: Vec<u8>,
}

/// Serialized native `CMoveRoute` (`[Chara+0x7c]` active route, `[Chara+0x90]` saved page route).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeMoveRoute {
    /// Six-byte native header (`[b1, b2, b3, b0, flags4, route_flags]` where `header[5]` bit 0
    /// is `repeat` and bit 1 is `skip_blocked`, matching `GamePro.exe` `0xa1143c` / `0xa11382`).
    pub header: [u8; 6],
    pub commands: Vec<NativeRouteCommand>,
}

impl NativeMoveRoute {
    pub const fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub const fn repeat(&self) -> bool {
        (self.header[5] & 0x01) != 0
    }

    pub const fn skip_blocked(&self) -> bool {
        (self.header[5] & 0x02) != 0
    }
}

/// Decoded character periodic auto-blink (`290 0x21`) or auto-flash (`290 0x31`) color pulse
/// (`Chara+0x100..+0x10c`, `sver >= 115`, `GamePro.exe` `0xa3f010..0xa3f202`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeActorAutoFlash {
    /// RGB offsets in `-100..=100` (wire-packed as `((r+100)<<16) | ((g+100)<<8) | (b+100)`).
    pub channels: [i16; 3],
    pub period: i32,
    pub phase: i32,
    /// `false` = `0x21` triangle wave (`2 * period`), `true` = `0x31` sawtooth wave (`period`).
    pub sawtooth: bool,
}

/// Decoded character one-shot flash (`290 0x01`, `Chara+0xd8..+0xe0`, `sver >= 157`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeActorFlash {
    /// RGB offsets in `-100..=100`.
    pub channels: [i16; 3],
    pub duration: i32,
    pub remaining: i32,
}

/// Decoded character triangle shake (`290 0x11`, `Chara+0xe4..+0xf4`, `sver >= 157`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeActorShake {
    pub x: i32,
    pub y: i32,
    pub count: i32,
    pub leg: i32,
    pub remaining: i32,
}

/// Picture attached to an actor via `290[chara] 0x341` (`Chara+0x1a4..+0x1bc`, `sver >= 147`,
/// `GamePro.exe` `0xa11700..0xa11930`: 4 layer buckets `-1, 0, 1, 2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeAttachedPicture {
    pub pic_id: i32,
    /// Relative draw layer (`-1` ground/under, `0` behind, `1` same, `2` above).
    pub relative_layer: i32,
    pub ignore_map_zoom: bool,
}

/// Decoded character/event state from `Chara::Load` (`0x9f9bd0`, Sec 2 events & Sec 5 hero/party).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeChara {
    pub id: i32,
    /// Position in WOLF half-tile coordinates (`[x2, y2]`).
    pub half_pos: [i32; 2],
    pub height_offset: i32,
    /// `[Chara+0xba]` `op=173` (`EraseEvent`) flag (`0xa052f2`, `0xa0550c`, `0xa06468`):
    /// `1` when erased on the active map (skips page selection, movement, triggers, and rendering).
    pub hidden_flag: u8,
    /// `sver >= 158` `[CMapEvent+0x36c/+0x370]` erase-fade timer `[remaining, duration]`
    /// (`GamePro.exe` `0x9f8a0d`, `0xa05322`, `0xa063b2`). Live `CMapEvent` instances use
    /// `[-1, -1]` (writing `[0, 0]` erases every map event on frame 1 when
    /// `behavior_version >= 356`); base `Chara` / `CHero` instances use `[0, 0]`.
    pub erase_fade: Option<[i32; 2]>,
    /// Map tile graphic ID (`>= 0`) or `-1` when using `graphic` CharaChip.
    pub tile_id: i32,
    pub graphic: NativeSavPath,
    pub opacity: i16,
    pub blend: i16,
    pub direction: i16,
    pub frame: i16,
    /// `[Chara+0x56]` active forced `op=201` move route flag (`0x9fb586` / `0xa11450`).
    pub forced_route_active: bool,
    /// `[Chara+0x57]` pass-through flag (`op 38/39`, `0xa104d8`).
    pub through: bool,
    /// `[Chara+0x7c]` currently executing move route (forced `201` if `forced_route_active`,
    /// otherwise autonomous page custom route).
    pub active_route: NativeMoveRoute,
    /// `[Chara+0x90]` displaced autonomous page route backed up while a forced `201` route runs.
    pub saved_page_route: NativeMoveRoute,
    pub move_type: i16,
    pub move_speed: i16,
    pub move_frequency: i16,
    pub anim_speed: i16,
    /// `[Chara+0xa4]` current command index into `active_route`.
    pub active_route_cursor: i16,
    /// `[Chara+0xa6]` saved command index into `saved_page_route`.
    pub saved_page_route_cursor: i16,
    /// `[Chara+0xaa]` direction-fix flag (`op 36/37`, `0xa104c0`).
    pub direction_fix: bool,
    /// `[Chara+0xab]` draw-above-player flag (`op 40/41`, `0xa104ea`).
    pub above_player: bool,
    /// `[Chara+0xac]` legacy non-walk flag (`Chara::Load` `0x9fae18`).
    pub walk_anim_off: bool,
    /// `[Chara+0xa8]` walking animation flag (`op 34/35`, `sver >= 112`).
    pub walk_anim_flag: Option<bool>,
    /// `[Chara+0xa9]` stationary step animation flag (`op 32/33`, `sver >= 112`).
    pub step_anim: bool,
    /// `[Chara+0x100..+0x10c]` periodic auto-blink/auto-flash (`290 0x21`/`0x31`, `sver >= 115`).
    pub auto_flash: Option<NativeActorAutoFlash>,
    /// `[Chara+0xb0]` step width in half-tiles (`1` = half-tile, `2` = full-tile; `sver >= 120`).
    pub step_width: Option<i32>,
    /// `[Chara+0x134]` target additive opacity delta (`290 0x41`, `sver >= 133`).
    pub opacity_offset: i32,
    /// `[Chara+0x134/+0x140/+0x13c]` active additive opacity tween (`290 0x41`, `sver >= 133`).
    pub opacity_offset_tween: Option<NativeScalarTween>,
    /// `[Chara+0x8/+0xc]` overlay CharaChip layers (`290 0x331`, `sver >= 138`; `sver >= 147`
    /// stores explicit signed `layer` key, earlier saves use 1-based sequence index).
    pub overlay_graphics: Vec<(i32, NativeSavPath)>,
    /// `[Chara+0x144]` forced 1-based sprite cell (`290 0x51`, `sver >= 138`).
    pub forced_cell: Option<u32>,
    /// `[Chara+0x150]` ScreenMask clipping flag (`290 0x73/0x83`, `sver >= 138`).
    pub masked: bool,
    /// `[Chara+0x158]` horizontal pixel offset (`9_1xx_xx7`, `sver >= 138`).
    pub offset_x: i32,
    /// `[Chara+0x15c]` vertical pixel offset (`9_1xx_xx8`, `sver >= 138`).
    pub offset_y: i32,
    /// `[Chara+0x148]` continuous walk animation override (`290 0x81`, `sver >= 139`).
    pub force_walk_anim: bool,
    /// `[Chara+0x50]` resting/standing pattern frame (`i16`, `op 50..52/56..57`, `sver >= 140`).
    pub standing_frame: Option<i16>,
    /// `[Chara+0x52]` page base direction (`i16`, paired with `[Chara+0x50]` in the 4-byte
    /// `sver >= 140` block, `GamePro.exe` `0x9f94d6` / `0xa0595e`).
    pub page_base_direction: Option<i16>,
    /// `[Chara+0x1a4..+0x1bc]` pictures attached to this actor (`290 0x341`, `sver >= 147`).
    pub attached_pictures: Vec<NativeAttachedPicture>,
    /// `[Chara+0x78]` route wait / cooldown ticks (`sver >= 148`).
    pub route_wait_frames: i32,
    /// `[Chara+0x1ec..+0x208]` dynamically cloned map-event page override (`sver >= 150`,
    /// `tag != 0` followed by 6 `i32`s, `GamePro.exe` `0x9f96bc` / `0x9fb090`).
    pub dynamic_clone_override: Option<(i32, [i32; 6])>,
    /// `[Chara+0x11c][0]` shadow graphic index (`sver >= 152`, `GamePro.exe` `0x9fb159`, `0xa04e6e`).
    pub shadow_graphic: Option<u8>,
    /// `[CMapEvent+0x30c]` Section 2 per-event trailing name override (`sver >= 156`,
    /// `flag != 0` followed by `str_u16`, `GamePro.exe` `0xa080a1`).
    pub event_name_override: Option<(u8, NativeSavPath)>,
    /// `[Chara+0xd8..+0xe0]` one-shot character flash (`290 0x01`, `sver >= 157`).
    pub flash: Option<NativeActorFlash>,
    /// `[Chara+0xe4..+0xf4]` active character shake (`290 0x11`, `sver >= 157`).
    pub shake: Option<NativeActorShake>,
}

impl Default for NativeChara {
    fn default() -> Self {
        Self {
            id: 0,
            half_pos: [0, 0],
            height_offset: 0,
            hidden_flag: 0,
            erase_fade: None,
            tile_id: -1,
            graphic: NativeSavPath::default(),
            opacity: 255,
            blend: 0,
            direction: 2,
            frame: 1,
            forced_route_active: false,
            through: false,
            active_route: NativeMoveRoute::default(),
            saved_page_route: NativeMoveRoute::default(),
            move_type: 0,
            move_speed: 3,
            move_frequency: 3,
            anim_speed: 2,
            active_route_cursor: 0,
            saved_page_route_cursor: 0,
            direction_fix: false,
            above_player: false,
            walk_anim_off: false,
            walk_anim_flag: Some(true),
            step_anim: false,
            auto_flash: None,
            step_width: None,
            opacity_offset: 0,
            opacity_offset_tween: None,
            overlay_graphics: Vec::new(),
            forced_cell: None,
            masked: false,
            offset_x: 0,
            offset_y: 0,
            force_walk_anim: false,
            standing_frame: Some(1),
            page_base_direction: None,
            attached_pictures: Vec::new(),
            route_wait_frames: 0,
            dynamic_clone_override: None,
            shadow_graphic: None,
            event_name_override: None,
            flash: None,
            shake: None,
        }
    }
}

/// Decoded Section 2 active map zoom tween (`sver >= 114`, `Map+0x1eb0..+0x1ed8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeZoomTween {
    pub from: [i32; 3],
    pub to: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
}

impl Default for NativeZoomTween {
    fn default() -> Self {
        Self {
            from: [0, 0, 100],
            to: [0, 0, 100],
            duration: 0,
            remaining: 0,
        }
    }
}

impl NativeZoomTween {
    pub const fn is_neutral(&self) -> bool {
        self.remaining <= 0 && self.to[2] == 100
    }
}

/// Decoded Section 2 active map, camera, tile buffer, tileset overrides, events, and zoom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeMapState {
    /// Active map ID (`-1` on mapless system/global saves such as `System.sav` / `SaveData99.sav`).
    pub map_id: i32,
    /// Top-left camera viewport offset in quarter logical pixels (`logical_px * 4`, matching
    /// `GamePro.exe` `[CMap+0x1ae4/+0x1ae8]`, `0xa0b650`, `0xa54a96` `Sys[104..105] = cam / 4`).
    pub camera_pos: [i32; 2],
    pub width: usize,
    pub height: usize,
    pub layers: usize,
    /// Optional flat `[layer][x][y]` tile override buffer (exact `.mps` layout).
    pub tiles: Option<Vec<i32>>,
    pub base_tile: NativeSavPath,
    pub autotiles: Vec<NativeSavPath>,
    /// Per-tile passability & overhead priority bitflags (`TileSet.flags`, `Map+0x9ea4`,
    /// serialized as `i32` for `sver >= 100` or `u8` for `sver < 100`).
    pub tile_flags: Vec<i32>,
    pub events: Vec<NativeChara>,
    /// Optional steady-state scene zoom `[center_x, center_y, percent]` (`sver >= 114`).
    pub zoom: Option<([i32; 2], i32)>,
    /// Full in-flight scene zoom tween (`sver >= 114`, `Map+0x1eb0..+0x1ed8`).
    pub zoom_tween: Option<NativeZoomTween>,
    /// Trailing `sver >= 114` map extra `i32` vector (`[CMap+0x1e98..+0x1e9c]`).
    pub extra_words: Vec<i32>,
}

/// Decoded Section 3 active BGM/BGS track state (`sver >= 108`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeAudioTrack {
    pub channel: i32,
    pub path: NativeSavPath,
    pub volume: i32,
    pub pitch: i32,
    pub loop_start_ms: i32,
    /// Stereo pan (`-255..=255`, `0` = center; `sver >= 147`, `CSystem+0xd90` / `CSystem+0xd94`,
    /// `Sys[93]` / `Sys[94]`).
    pub pan: i32,
}

/// Decoded Section 3 `sver >= 137` map/screen HSB filter tween (`CSystem+0xb88..+0xc00`,
/// `GamePro.exe` `0x963418..0x9637f8`, `0x969f90..0x96a43d`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NativeHsbTween {
    pub from: [i32; 3],
    pub to: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
    /// `true` for absolute hue lock / colorize (`290 0xC2`/`0x112`, `CSystem+0xb8c`/`+0xb90 == 1`).
    pub hue_lock: bool,
}

impl NativeHsbTween {
    pub const fn is_neutral(self) -> bool {
        !self.hue_lock
            && self.remaining <= 0
            && self.to[0] == 0
            && self.to[1] == 0
            && self.to[2] == 0
    }
}

/// Decoded Section 3 `sver >= 137` map/screen Gaussian blur tween (`CSystem+0xbbc..+0xc00`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NativeBlurTween {
    pub from: i32,
    pub to: i32,
    pub duration: i32,
    pub remaining: i32,
}

impl NativeBlurTween {
    pub const fn is_neutral(self) -> bool {
        self.remaining <= 0 && self.to == 0
    }
}

/// Decoded Section 3 `sver >= 137` map & full-screen HSB/Gaussian-blur filter state
/// (`CSystem+0xb88..+0xc00`, `290` `0xA2`/`0xB2`/`0xC2`/`0xD2`/`0x102`/`0x112`/`0x122`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NativeScreenFilters {
    pub enabled: bool,
    pub map_hsb: NativeHsbTween,
    pub map_blur: NativeBlurTween,
    pub screen_hsb: NativeHsbTween,
    pub screen_blur: NativeBlurTween,
}

/// Decoded Section 3 media, screen tone/flash, filters, input policy, and key-assignment state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSystemMedia {
    pub bgm: Option<NativeAudioTrack>,
    pub bgs: Vec<NativeAudioTrack>,
    /// `[CSystem+0x8dc]` current BGM System DB Type 1 row index (`-1` = none, `-3` = direct file
    /// path, `>= 0` = System DB Type 1 row; writing `0` triggers missing-BGM errors on reload).
    pub bgm_sdb_index: i32,
    /// `[CSystem+0x8e0]` BGS channel -> System DB Type 2 row index pairs (`sver >= 147`;
    /// `< 147` serializes a single `i32` from slot 0, default `-1`).
    pub bgs_sdb_indices: Vec<(i32, i32)>,
    /// `[CSystem+0x0]` native float scale bits (default `1.0f32.to_bits() == 0x3F80_0000`).
    pub game_speed_scale_bits: u32,
    /// `[CSystem+0x938]` auxiliary system state word.
    pub system_extra_word: i32,
    /// `[CSystem+0x998]` camera scroll lock bitmask (`bit 0 = lock X, bit 1 = lock Y`).
    pub scroll_lock_mask: i32,
    /// `sver >= 100` `[CSystem+0x9a4/+0x9a8/+0x9ac]` system graphic override `(sdb_row, param, flag)`
    /// (default `(-1, 10, 1)`; `sdb_row >= 0` overrides System DB Type 11).
    pub system_graphic_override: (i32, i32, u8),
    /// `sver >= 110` `[CSystem+0xafd]` map tile & shadow layer draw enable (`GamePro.exe`
    /// `0xa04e40`, `0xa04e8e`, `0xa04f8b`, `0xa0ff28`; `false` hides all map tile layers).
    pub map_draw_enabled: bool,
    /// Section 3 32-byte screen tone & flash block (`Game.exe` `0x8f4..0x914`, `0x4b0398..0x4b057d`).
    pub screen_tone: ScreenToneFlash,
    /// Section 3 `sver >= 101` 24-byte key-assignment table (`6 × i32`, default
    /// [`DEFAULT_NATIVE_KEY_ASSIGNS`]).
    pub key_assigns: [i32; 6],
    /// Section 3 `sver >= 137` map & screen HSB/blur filter tweens (`CSystem+0xb88..+0xc00`).
    pub screen_filters: NativeScreenFilters,
    /// Section 3 `sver >= 141` `op=126` input enable/disable policy (`CSystem+0xc7c..+0xd8b`,
    /// 272 bytes: 7 × `(logical, player)` button pairs + 256 raw keys + mouse + pad).
    pub input_policy: Option<InputPolicy>,
}

impl Default for NativeSystemMedia {
    fn default() -> Self {
        Self {
            bgm: None,
            bgs: Vec::new(),
            bgm_sdb_index: -1,
            bgs_sdb_indices: vec![(0, -1)],
            game_speed_scale_bits: 1.0_f32.to_bits(),
            system_extra_word: 0,
            scroll_lock_mask: 0,
            system_graphic_override: (-1, 10, 1),
            map_draw_enabled: true,
            screen_tone: ScreenToneFlash::default(),
            key_assigns: DEFAULT_NATIVE_KEY_ASSIGNS,
            screen_filters: NativeScreenFilters::default(),
            input_policy: None,
        }
    }
}

/// Decoded Section 5 hero, party followers, and caterpillar trail history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeHeroState {
    pub hero: NativeChara,
    pub followers: Vec<NativeChara>,
    pub caterpillar_enabled: bool,
    pub party_flag: bool,
    pub trail: Vec<i32>,
    pub pixel_trail: Vec<[i32; 2]>,
}

/// 2-axis linear picture effect tween (`0x020` offset, `0x0B0` rot-scale offset, `0x0C0` scale).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeAxisTween {
    pub from: [i32; 2],
    pub to: [i32; 2],
    pub duration: i32,
    pub remaining: i32,
}

impl NativeAxisTween {
    pub const fn constant(v: [i32; 2]) -> Self {
        Self {
            from: v,
            to: v,
            duration: 0,
            remaining: 0,
        }
    }

    pub const fn zero() -> Self {
        Self::constant([0, 0])
    }
}

/// 1-axis linear picture effect tween (`0x0D0` rotation offset, `0x0E0` opacity offset).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeScalarTween {
    pub from: i32,
    pub to: i32,
    pub duration: i32,
    pub remaining: i32,
}

/// Persistent RGB tone tween (`op=290 0x010`, `Pic+0x39c..+0x3a8`; channels in `0..=200`, neutral `100`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeColorTransition {
    pub from_rgb: [i32; 3],
    pub to_rgb: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
}

impl Default for NativeColorTransition {
    fn default() -> Self {
        Self {
            from_rgb: [100, 100, 100],
            to_rgb: [100, 100, 100],
            duration: 0,
            remaining: 0,
        }
    }
}

/// Periodic auto-blink (`0x050`) / auto-flash (`0x060`) picture color effect (`Pic+0x400..+0x40c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeColorEffect {
    pub rgb: [i32; 3],
    pub duration: i32,
    pub phase: i32,
    pub sawtooth: bool,
}

/// Triangular additive scale pulse (`op=290 0x070`, `Pic+0x410..+0x420`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeScalePulse {
    pub amount: [i32; 2],
    pub duration: i32,
    pub remaining: i32,
    pub pause: i32,
}

/// Divided-sheet pattern animation (`op=290 0x080/0x090/0x0A0`, `Pic+0x424..+0x438`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativePatternAnim {
    pub first: i32,
    pub last: i32,
    pub duration: i32,
    pub remaining: i32,
    pub mode: i32,
    pub current: i32,
}

/// Transient one-shot picture flash (`0x000` `Pic+0x384`) or blink (`0x110` `Pic+0x390`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeColorFlash {
    pub rgb: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
}

/// Active triangle swing/shake (`op=290 0x030`, `Pic+0x3c4..+0x3dc`, `sver >= 157`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeSwing {
    pub x: i32,
    pub y: i32,
    pub cur_x: i32,
    pub cur_y: i32,
    pub count: i32,
    pub leg: i32,
    pub remaining: i32,
}

/// 4-corner free deformation state (`Pic+0x2e8`, `+0x268..+0x2e0`, `sver >= 114`).
///
/// Corners are normalized to clockwise `[TL, TR, BR, BL]` order (matching `PictureEntry` /
/// `QuadGeometry::FreeCorners`); [`super::sections_pic`] converts to/from native `.sav` wire
/// Z-order `[TL, TR, BL, BR]` (`GamePro.exe` `0x99a432..0x99a47f`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeFreeDeform {
    pub active: bool,
    pub to_corners: [[i32; 2]; 4],
    pub from_corners: Option<[[i32; 2]; 4]>,
}

/// Video picture playback state (`op=290 0x120/0x130/0x140`, `Pic+0x4f0..+0x500`, `sver >= 135`).
///
/// Verified `GamePro.exe` wire order (`0x989710`, `0x98c240`, `0x9a011b..0x9a0219`):
/// `[position_ms (+0x4f0), playing (+0x4f4), looping (+0x4f8), volume_pct (+0x4fc), speed_pct (+0x500)]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeVideoState {
    pub position_ms: i32,
    pub playing: i32,
    pub looping: i32,
    pub volume_pct: i32,
    pub speed_pct: i32,
}

/// Persisted Section 6 ScreenMask replay entry (`sver >= 147`, `0x9875c0` / `0x9877d0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeScreenMaskEntry {
    pub path: NativeSavPath,
    pub x: i32,
    pub y: i32,
    /// Mode/flag word: empty `path` with `mode == 0` is Clear, `mode == 1` is Fill;
    /// non-empty `path` encodes `AndImage`/`OrImage` & centered origin.
    pub mode: i32,
}

/// Decoded Section 6 picture slot entry (`Pic::Load` `0x98a040` / `Pic::Save` `0x987e80`).
///
/// Note: Verified against `GamePro.exe` (`0x987e80`, `0x99f7f0`), per-picture delayed command
/// queues (`Pic+0x2f8`/`+0x2ec`) are strictly transient in memory and are NOT serialized into
/// PC native `.sav` binaries. All in-flight `op=150` and `op=290` tweens and conversion filter
/// stacks ARE persisted and parsed into this structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePicture {
    pub id: i32,
    /// `[Pic+0x318]` active fade-out delete flag (`0x99f6fe`, `0x9a022b`, `0x9a859f`).
    pub deleting: bool,
    /// `[Pic+0x319]` freed/deleted picture slot flag (`0x99f717`).
    pub deleted: bool,
    pub anchor: u16,
    /// `0` = image file / procedural shape, `1` = dynamic text, `2` = simple window.
    pub pic_type: u8,
    pub special_flag: u8,
    pub content: NativeSavPath,
    /// Target position `[to_x, to_y]` (`Pic+0x1d0`, `+0x1e0`).
    pub position: [i32; 2],
    /// Start position `[from_x, from_y]` (`Pic+0x1d8`, `+0x1e8`, `sver >= 154`).
    pub from_position: Option<[i32; 2]>,
    pub div_x: i32,
    pub div_y: i32,
    pub pattern: i32,
    /// Target opacity (`Pic+0x1f8`).
    pub opacity: i32,
    /// Start opacity (`Pic+0x1fc`, `sver >= 155`).
    pub from_opacity: Option<i32>,
    pub blend: i32,
    /// In-flight `op=150` remaining ticks (`Pic+0x208`; `-1` when settled).
    pub remaining: i32,
    /// In-flight `op=150` total duration (`Pic+0x20c`).
    pub duration: i32,
    /// Target scale `[to_sx, to_sy]` (`Pic+0x228`, `+0x238`).
    pub scale_x: i32,
    pub scale_y: i32,
    /// Start scale `[from_sx, from_sy]` (`Pic+0x230`, `+0x240`, `sver >= 155`).
    pub from_scale: Option<[i32; 2]>,
    /// Target angle (`Pic+0x210`, 0.1° units).
    pub angle: i32,
    /// Start angle (`Pic+0x214`, `sver >= 155`).
    pub from_angle: Option<i32>,
    /// Base `op=150` additive RGB color (`Pic+0x248..+0x25c`, signed `[-255, 255]`, `0` = neutral).
    pub base_color_to: [i32; 3],
    pub base_color_from: [i32; 3],
    /// Legacy alias exposing `color_transition.to_rgb` (`0..=200`, neutral `100`).
    pub color_rgb: [i32; 3],
    /// `op=290 0x010` color tone tween (`Pic+0x39c..+0x3a8`, `sver >= 105`).
    pub color_transition: NativeColorTransition,
    /// `op=290 0x020` screen-space offset tween (`Pic+0x3ac..+0x3c0`, `sver >= 105`).
    pub offset_effect: NativeAxisTween,
    /// `op=290 0x040` picture zoom tween (`Pic+0x3e0..+0x3fc`, `sver >= 105`).
    pub zoom: NativeZoomTween,
    /// `[Pic+0x306]` map-linked coordinate flag (`op=150` `0x0200_0000`, `sver >= 107`, `0x993923`).
    pub map_relative: bool,
    /// `[Pic+0x307]` native draw mode flag byte (`sver >= 114`, `0x9939db`).
    pub mode_307: bool,
    /// `[Pic+0x558]` ScreenMask participation flag (`sver >= 137`, `0x9a82cf -> SetUseMaskScreenFlag`).
    pub masked: bool,
    /// `[Pic+0x4ec]` nearest-neighbor sharp scaling flag (`Sys[123]`, `sver >= 129`, `0x9a82e7`).
    pub sharp: bool,
    /// 4-corner free deformation (`sver >= 114`).
    pub free_deform: Option<NativeFreeDeform>,
    /// `op=290 0x050/0x060` periodic color effect (`sver >= 115`).
    pub color_effect: Option<NativeColorEffect>,
    /// `op=290 0x070` scale pulse (`sver >= 116`).
    pub scale_pulse: Option<NativeScalePulse>,
    /// `op=290 0x080/0x090/0x0A0` pattern animation (`sver >= 117`).
    pub pattern_anim: Option<NativePatternAnim>,
    /// `[Pic+0x4e0..+0x4e8]` procedural shape descriptor (`sver >= 118`, `GamePro.exe`
    /// `0x993a26..0x993c71`): `[shape_type (-1/0=Sq/1=Line/2=Cir/3=Tri), tri_dir (-1/1..4), filled (1/0)]`.
    pub shape_meta: [i32; 3],
    /// `op=290 0x0B0` rotation- & scale-aware local offset (`sver >= 129`).
    pub rot_scale_offset: NativeAxisTween,
    /// `op=290 0x0C0` scale multiplier tween (`sver >= 129`, default `[100, 100]`).
    pub scale_effect: NativeAxisTween,
    /// `op=290 0x0D0` additive rotation offset tween (`sver >= 129`).
    pub rotation_effect: NativeScalarTween,
    /// `op=290 0x0E0` additive opacity offset tween (`sver >= 129`).
    pub opacity_effect: NativeScalarTween,
    /// `op=290 0x120/0x130/0x140` video state (`sver >= 135`).
    pub video: Option<NativeVideoState>,
    /// `op=290 0x150..0x1A0` ordered conversion filter stack (`Pic+0x50c`, `sver >= 137`).
    pub conversion_filters: Vec<Vec<i32>>,
    /// `[Pic+0x55c]` special dynamic source marker (`sver >= 137`, `GamePro.exe` `0x98c8d5..0x98c8ef`):
    /// `0` = normal, `1` = `<SCREENSHOT>`, `2` = `<MAP_SCREENSHOT>`, `3` = `<XY_IMAGE>`/`<XYN_IMAGE>`.
    pub special_source_kind: i32,
    /// `<CUT>` source crop `[x, y, w, h]` (`Pic+0x564..+0x574`, `sver >= 137`).
    pub crop_rect: Option<[i32; 4]>,
    /// `op=290 0x1C0` picture draw priority (`Pic+0x58c`, `sver >= 143`).
    pub draw_priority: i32,
    /// Procedural shape outline thickness (`Pic+0x590`, `sver >= 145`, default `1`).
    pub line_thickness: i32,
    /// `op=290 0x000` one-shot linear flash (`Pic+0x384..+0x38c`, `sver >= 157`).
    pub color_overlay: Option<NativeColorFlash>,
    /// `op=290 0x110` one-shot triangle blink (`Pic+0x390..+0x398`, `sver >= 157`).
    pub color_flash: Option<NativeColorFlash>,
    /// `op=290 0x030` triangle swing/shake (`Pic+0x3c4..+0x3dc`, `sver >= 157`).
    pub swing: Option<NativeSwing>,
}

/// One entry in Section 8 WOLF replay input stream (`0x94c300` / `0x94be30`, `flag == 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeReplayEntry {
    /// Input key frame (`kind < 0xFA`; `kind >= 1` unpacks `buttons` bits 0..7 as the 8 virtual
    /// keys in `GamePro.exe` `0x94c216..0x94c292`; `kind == 0` is an idle frame).
    Input { kind: u8, buttons: u8 },
    /// `kind == 0xFA`: replay RNG seed load (`シード読込 %d`, `0x94bf10`).
    SeedLoad(i32),
    /// `kind == 0xFB`: replay RNG seed assertion (`乱数シードが違います`, `0x94bf72`).
    SeedCheck(i32),
    /// Any other 4-byte extended replay event (`kind >= 0xFC`).
    Extended { tag: u8, value: i32 },
}

/// Decoded Section 8 WOLF replay stream (`CReplay`, `GamePro.exe` `0x94c2b0` / `0x94c300`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeReplayStream {
    /// `true` when Section 8 header byte is `1` (replay recording attached).
    pub enabled: bool,
    pub entries: Vec<NativeReplayEntry>,
}

impl NativeReplayStream {
    /// Returns legacy compact input button bytes (entries with `kind < 0xFA`, capped at 256).
    pub fn legacy_input_bytes(&self) -> Vec<u8> {
        self.entries
            .iter()
            .filter_map(|e| match *e {
                NativeReplayEntry::Input { buttons, .. } => Some(buttons),
                _ => None,
            })
            .take(256)
            .collect()
    }

    /// Returns the first `0xFA` replay RNG seed recorded in this stream, if any.
    pub fn initial_seed(&self) -> Option<i32> {
        self.entries.iter().find_map(|e| match *e {
            NativeReplayEntry::SeedLoad(seed) => Some(seed),
            _ => None,
        })
    }
}
