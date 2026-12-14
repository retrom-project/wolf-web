//! Unified top-level deterministic WOLF RPG Editor runtime loop ([`WolfEngine`]).
//!
//! Coordinates [`WorldState`], [`Vm`], [`MapScene`], [`PictureManager`], [`AudioController`],
//! and [`crate::save`] over platform-agnostic [`AssetHost`] and [`SaveStore`] traits with zero
//! OS filesystem, windowing, or audio-device coupling.

use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::audio::{AudioController, AudioError};
use crate::host::{
    AssetHost, AudioCommand, Diagnostic, DiagnosticSeverity, ExecutionMode, HostError, InputState,
    SaveStore, TextMetricsProvider, VideoCommand, push_diagnostic_dedup,
};
use crate::picture::{PictureError, PictureManager};
use crate::render_scene::{
    BlendMode, DrawQuad, DynamicTextOverlay, NineSliceSpec, QuadGeometry, RenderLayer, RenderScene,
    TextureRef, UvRect,
};
use crate::rich_text::{
    LayoutOptions, RichTextLayoutCarry, layout_rich_text_lenient,
    layout_rich_text_lenient_with_carry, layout_to_overlay_runs_padded,
    merge_visible_overlay_runs_with_shadows, resolve_rich_text_cursor_scale,
    snap_text_overlay_rect,
};
use crate::save::{
    EngineSnapshot, SAVE_FORMAT_VERSION, SaveError, SaveHeader, SaveReadCache, SaveRequest,
    SaveSlotRef, load_snapshot, save_snapshot,
};
use crate::scene::{
    MapParallaxState, MapScene, MapTransferRequest, SceneEffect, SceneError,
    resolve_fog_image_dimensions, resolve_initial_position,
};
use crate::stuck::{DEFAULT_STUCK_DETECT_TICKS, StuckDetector, StuckReport};
use crate::vm::{
    AssetBackedTextMetrics, ChoiceState, DEFAULT_INSTRUCTION_BUDGET, ProgramId, ProgramLibrary, Vm,
    VmConfig, VmError, VmSubsystems, apply_system_button_bindings, resolve_default_text_font_size,
};
use crate::world::{WorldError, WorldState};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use wolf_data::{
    DataError, GameConfig, GameIni, ParseOptions, TileSetData, parse_common_events, parse_database,
    parse_database_project, parse_game, parse_game_ini, parse_map, parse_tilesets,
};
use wolf_vfs::{
    BasicDataKind, VfsError, unprotect_basic_data, unprotect_database_project, unprotect_map_data,
};

/// Reserved [`TextureRef::DynamicText`] picture ID for built-in `101` Message window text.
pub const MESSAGE_OVERLAY_PICTURE_ID: i32 = -900_001;
/// Reserved base [`TextureRef::DynamicText`] picture ID for built-in `102` Choice options.
pub const CHOICE_OVERLAY_PICTURE_ID_BASE: i32 = -900_100;

/// Errors returned while booting or stepping [`WolfEngine`].
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("boot error: {0}")]
    Boot(String),
    #[error("unsupported legacy format: {0}")]
    UnsupportedLegacyFormat(String),
    #[error("data parse error ({path}): {source}")]
    Data {
        path: String,
        #[source]
        source: DataError,
    },
    #[error("basic data unprotect error ({path}): {source}")]
    Vfs {
        path: String,
        #[source]
        source: VfsError,
    },
    #[error("host error: {0}")]
    Host(#[from] HostError),
    #[error("world error: {0}")]
    World(#[from] WorldError),
    #[error("VM error: {0}")]
    Vm(#[from] VmError),
    #[error("scene error: {0}")]
    Scene(#[from] SceneError),
    #[error("picture error: {0}")]
    Picture(#[from] PictureError),
    #[error("audio error: {0}")]
    Audio(#[from] AudioError),
    #[error("save error: {0}")]
    Save(#[from] SaveError),
}

/// Configuration for booting [`WolfEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineConfig {
    pub execution_mode: ExecutionMode,
    pub instruction_budget_per_tick: usize,
    pub initial_rng_seed: u32,
    pub fallback_viewport: [u32; 2],
    /// Optional 3x3 9-slice window skin image path for built-in `101`/`102` overlays.
    pub window_skin_path: Option<String>,
    /// Optional internal HiDPI backing framebuffer multiplier (`Some(1..=4)`).
    /// `None` (default) selects [`RenderScene::recommended_render_scale`] (`2` for `<= 480×360`, else `1`).
    #[serde(default)]
    pub render_scale: Option<u32>,
    /// Consecutive stagnant ticks before emitting a `#56` [`StuckReport`] diagnostic (`0` disables; default `600`).
    #[serde(default = "default_stuck_detect_ticks")]
    pub stuck_detect_ticks: u64,
}

const fn default_stuck_detect_ticks() -> u64 {
    DEFAULT_STUCK_DETECT_TICKS
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            execution_mode: ExecutionMode::Compat,
            instruction_budget_per_tick: DEFAULT_INSTRUCTION_BUDGET,
            initial_rng_seed: 1,
            fallback_viewport: [640, 480],
            window_skin_path: None,
            render_scale: None,
            stuck_detect_ticks: DEFAULT_STUCK_DETECT_TICKS,
        }
    }
}

/// Pure-data output of a single 60Hz [`WolfEngine::step_tick`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickOutput {
    pub tick: u64,
    pub render_scene: RenderScene,
    pub audio_commands: Vec<AudioCommand>,
    pub video_commands: Vec<VideoCommand>,
    pub diagnostics: Vec<Diagnostic>,
    pub exit_requested: bool,
    #[serde(default)]
    pub return_to_title_requested: bool,
    pub active_map_id: Option<u32>,
    /// Populated at most once per unique stuck state signature when `#56` wait-condition detection triggers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck_report: Option<StuckReport>,
}

/// Complete deterministic WOLF RPG Editor runtime engine.
pub struct WolfEngine {
    pub config: EngineConfig,
    pub game_config: GameConfig,
    pub game_ini: GameIni,
    pub game_identity: String,
    pub viewport: [u32; 2],
    /// Internal HiDPI backing framebuffer multiplier (`1..=4`; logical coordinates stay at `viewport`).
    pub render_scale: u32,
    pub tilesets: TileSetData,
    pub library: ProgramLibrary,
    pub world: WorldState,
    boot_static_databases: crate::world::DatabaseBank,
    pub vm: Vm,
    pub scene: Option<MapScene>,
    pub pictures: PictureManager,
    pub audio: AudioController,
    pub tick_count: u64,
    pub exit_requested: bool,
    pub return_to_title_requested: bool,
    /// Native `Game.dat cfg[4]` frame-step multiplier (`1` at 60 FPS, `2` at 30 FPS, clamped `1..=4`).
    frame_step: i32,
    /// Last rounded logical pointer coordinates observed from the host (used so script writes to
    /// `Sys[71]`/`Sys[72]` are preserved until the host actually reports a pointer movement).
    last_host_pointer_pos: Option<[i32; 2]>,
    prev_confirm_down: bool,
    ui_text_revision: u64,
    last_message_visible: String,
    last_choice_signature: Vec<String>,
    save_read_cache: SaveReadCache,
    stuck_detector: StuckDetector,
}

impl WolfEngine {
    /// Boots a complete WOLF RPG Editor game from `assets` and `saves`.
    ///
    /// Loads `BasicData/Game.dat`, optional `Game.ini`, `SysDatabase.dat`, optional `DataBase.dat`
    /// and `CDataBase.dat` (plus optional `.project` companions), `CommonEvent.dat`,
    /// `TileSetData.dat`, resolves the startup map and tile coordinates from `SysDB` type 7,
    /// loads the initial `.mps` map, selects initial event pages, and starts initial map BGM/BGS.
    pub fn boot(
        assets: &mut dyn AssetHost,
        _saves: &mut dyn SaveStore,
        config: EngineConfig,
    ) -> Result<Self, EngineError> {
        let parse_opts = ParseOptions::default();

        // 1. Parse BasicData/Game.dat (or pre-2.0 root `Game.dat` fallback, #26), unprotecting
        //    WOLF 1.x / 2.0x / Pro v1/v3.3/v3.5 headers cleanly. If only an unparseable alpha
        //    layout (`SysDataBaseBasic.dat` / unreadable root `Game.dat`) is present, emit a
        //    clear `UnsupportedLegacyFormat` error.
        let game_dat_path = if assets.exists("BasicData/Game.dat") {
            "BasicData/Game.dat"
        } else if assets.exists("Game.dat") {
            "Game.dat"
        } else if assets.exists("BasicData/SysDataBaseBasic.dat")
            || assets.exists("BasicData/SysDataBaseBasic.project")
        {
            return Err(EngineError::UnsupportedLegacyFormat(
                "WOLF RPG Editor alpha/pre-2.0 layout detected (BasicData/SysDataBaseBasic.dat without Game.dat); wolf-web supports WOLF 1.x–3.x".into(),
            ));
        } else {
            "BasicData/Game.dat"
        };
        let raw_game_bytes = assets.read_bytes(game_dat_path)?;
        let game_bytes = match unprotect_basic_data(&raw_game_bytes, BasicDataKind::GameDat) {
            Ok(bytes) => bytes,
            Err(_) if game_dat_path == "Game.dat" => {
                return Err(EngineError::UnsupportedLegacyFormat(
                    "WOLF RPG Editor alpha/pre-2.0 layout detected (unparseable root Game.dat without BasicData/Game.dat)".into(),
                ));
            }
            Err(source) => {
                return Err(EngineError::Vfs {
                    path: game_dat_path.into(),
                    source,
                });
            }
        };
        let game_config = match parse_game(&game_bytes, &parse_opts) {
            Ok(cfg) => cfg,
            Err(_) if game_dat_path == "Game.dat" => {
                return Err(EngineError::UnsupportedLegacyFormat(
                    "WOLF RPG Editor alpha/pre-2.0 layout detected (unparseable root Game.dat without BasicData/Game.dat)".into(),
                ));
            }
            Err(source) => {
                return Err(EngineError::Data {
                    path: game_dat_path.into(),
                    source,
                });
            }
        };
        let viewport = game_config
            .logical_resolution()
            .map(|(w, h)| [w, h])
            .unwrap_or(config.fallback_viewport);
        // Sys[119] (`9_000_119`): WOLF base screen magnification (`1..=3`, from `Game.dat`
        // `configuration[32]` on WOLF 3.x or `configuration[21]` on WOLF 2.20+).
        // Honor `resolve_rich_text_cursor_scale(viewport, base_screen_scale)` as the default
        // HiDPI backing scale whenever the resulting backing framebuffer fits within 1080p
        // (e.g. 640x360 @ 2x -> 1280x720) so high-res fonts, portraits, and native backbuffer
        // `EdgeSize` match `GamePro.exe`.
        let base_screen_scale = resolve_base_screen_scale(&game_config);
        let native_draw_scale =
            resolve_rich_text_cursor_scale(viewport, base_screen_scale).max(1) as u32;
        let default_render_scale = RenderScene::recommended_render_scale(viewport).max(
            if viewport[0].saturating_mul(native_draw_scale) <= 1920
                && viewport[1].saturating_mul(native_draw_scale) <= 1080
            {
                native_draw_scale
            } else {
                1
            },
        );
        let render_scale = config
            .render_scale
            .unwrap_or(default_render_scale)
            .clamp(1, 4);
        let game_identity = game_config.title.as_str().to_owned();

        // 2. Parse optional Game.ini
        let game_ini = if assets.exists("Game.ini") {
            let ini_bytes = assets.read_bytes("Game.ini")?;
            parse_game_ini(&ini_bytes, &parse_opts).map_err(|source| EngineError::Data {
                path: "Game.ini".into(),
                source,
            })?
        } else {
            GameIni::default()
        };

        // 3. Initialize WorldState and load Databases (+ optional .project companions)
        let mut world = WorldState::new();
        world.execution_mode = config.execution_mode;
        world.rng.set_state(config.initial_rng_seed.max(1));
        world.systems.set_string(60, game_identity.clone())?;
        world.systems.set_string(79, game_identity.clone())?;
        // SysS[80] (`[読]ゲーム名 追記` / `title_plus`) & SysS[10] (`主人公 キャラ画像名` boot default).
        if let Some(title_plus) = game_config.extra_strings.first() {
            world
                .systems
                .set_string(80, title_plus.as_str().to_owned())?;
        }
        if !game_config.default_character_graphic.as_str().is_empty() {
            world.systems.set_string(
                10,
                game_config.default_character_graphic.as_str().to_owned(),
            )?;
        }
        // SysS[70] (`[読]ゲームパッドの種別`): initialized empty at boot, synced live from `input.pad_connected`.
        world.systems.set_string(70, String::new())?;
        if let Some(ver) = game_config.native_version_word() {
            world.systems.set_string(71, ver.to_string())?;
        }
        // Sys[8] (`9_000_008`): native WOLF default message/choice font size on boot
        // (`A_Long_Stroll.exe` `0x471b50`, `GamePro.exe` `0x9613f5`): `12` on 320x240,
        // `22` on 640x480, `28` on 800x600+.
        let default_sys8 = if viewport[0] >= 800 {
            28
        } else if viewport[0] >= 640 {
            22
        } else {
            12
        };
        world.systems.set_number(8, default_sys8);
        // IDA-verified platform system variable defaults (`GamePro.exe` `0x959f14..0x959f3e`,
        // `native_system.rs:14-42` + WOLF 2.x/3.x `Sys[84]` & `Sys[111, 115..=118]`):
        // - Sys[9]  = built-in `101` Message reveal speed (`120` = 4 units/tick at 60Hz)
        // - Sys[10] = built-in `101` Message opening wait frames (`1`)
        // - Sys[11] = `150` Picture string display speed (`1_000_000` = instant)
        // - Sys[14] = built-in message/choice default control flag (`1`)
        world.systems.set_number(9, 120);
        world.systems.set_number(10, 1);
        world.systems.set_number(11, 1_000_000);
        world.systems.set_number(14, 1);
        // Official WOLF default key-repeat delay (Sys[15]=25) and interval (Sys[16]=15) frames.
        world.systems.set_number(7, 0);
        world.systems.set_number(15, 25);
        world.systems.set_number(16, 15);
        world.systems.set_number(17, -1);
        world.systems.set_number(18, -1);
        world.systems.set_number(19, -1);
        world.systems.set_number(22, 0);
        world.systems.set_number(25, -1);
        // Sys[37] (`パーティーのキャラ間隔`): default 1 player step lag per caterpillar follower.
        world.systems.set_number(37, 1);
        world.sync_deterministic_clock(0);
        // Official WOLF key/gamepad display labels (SysS[1..=6], IDA `sub_9A57D0`).
        for (slot, label) in [
            (1i32, "Z"),
            (2, "X"),
            (3, "C"),
            (4, "ボタン1"),
            (5, "ボタン2"),
            (6, "ボタン3"),
        ] {
            world.systems.set_string(slot, label.to_owned())?;
        }
        // Sys[84] (`9_000_084`): IDA `sub_9D08D0 case 84` exact screen size class
        // (`0`=320x240, `1`=640x480, `2`=800x600, `-1`=custom resolution such as 1024x576 / 1280x720).
        let screen_size_class = crate::world::wolf_screen_size_class(viewport);
        world.systems.set_number(20, -1);
        // Native WOLF boot defaults for map foreground fog (`フォグ`, `imouto_game.exe` `0x471eaf..0x471ee3`):
        // Sys[61]=-1 (disabled), Sys[62]=0, Sys[63]=0, Sys[64]=0 (Normal), Sys[65]=255 (opaque).
        world.systems.set_number(61, -1);
        world.systems.set_number(62, 0);
        world.systems.set_number(63, 0);
        world.systems.set_number(64, 0);
        world.systems.set_number(65, 255);
        // Sys[31]/[32]: deterministic target FPS (`60 / frame_step`); Sys[87..=91]=-1 (followers
        // inherit player shadow `Sys[36]`); Sys[120]=0 (fresh boot); Sys[125]=5; Sys[131..=132]=0
        // (camera center offset).
        let frame_step = resolve_frame_step(&game_config);
        let target_fps = (60 / frame_step).clamp(15, 60);
        world.systems.set_number(31, target_fps);
        world.systems.set_number(32, target_fps);
        world.systems.set_number(74, 1);
        world.systems.set_number(84, screen_size_class);
        world.systems.set_number(85, 0);
        for slot in 87..=91 {
            world.systems.set_number(slot, -1);
        }
        world.systems.set_number(111, 1);
        world.systems.set_number(113, 0);
        world.systems.set_number(120, 0);
        world.systems.set_number(125, 5);
        world.systems.set_number(131, 0);
        world.systems.set_number(132, 0);
        world.systems.set_number(134, 1);
        world.systems.set_number(135, 1);
        world.systems.set_number(136, 1000);
        world.systems.set_number(
            140,
            i32::from(game_config.configuration.get(18).copied().unwrap_or(0) != 0),
        );
        world.systems.set_number(143, 0);
        world.systems.set_number(150, 0);
        world.systems.set_number(163, 1);
        world.behavior_version = game_config.behavior_version_word();
        world.game_language_id = resolve_game_language_id(&game_config);
        // WOLF Pro multi-language OS/title language flag (`0` = JP, `1` = EN, read by Pro titles
        // like Don't Return to Wonderland Demo `CE#8[130]` / `CE#23[20]`; Standard 3.72 leaves it unmapped).
        world
            .systems
            .set_number(141, i32::from(world.game_language_id == 2));
        world.is_utf8 = game_config.is_utf8;
        world.db_250_type_coercion = game_config
            .configuration
            .get(37)
            .copied()
            .is_some_and(|b| (b as i8) >= 1);
        world.numpad_diagonal_enabled =
            game_config.configuration.get(40).copied().unwrap_or(0) == 1;
        world
            .systems
            .set_number(114, world.effective_behavior_version());
        world.systems.set_number(
            115,
            i32::from(game_config.native_version_word().unwrap_or(220)),
        );
        world.systems.set_number(116, viewport[0] as i32);
        world.systems.set_number(117, viewport[1] as i32);
        world
            .systems
            .set_number(118, i32::from(game_config.tile_size().unwrap_or(32)));
        // Native WOLF boot defaults for `Sys[1..=4]` (message/choice screen coords via `-1` reset,
        // verified across `Circle.exe` `0x43f958`, `A_Long_Stroll.exe` `0x43e0d4`, `Drago Noka` `0x44551f`).
        for idx in 1..=4 {
            let _ = world.write_system_number(idx, -1);
        }
        // IDA `native_system.rs:31-42` (`960CCF..960D01` / `9BDC40`): default keyboard & gamepad
        // action bindings (`Sys[52..=54]` = Z/X/C + 100; `Sys[55..=57]` = Pad 301/302/303).
        for (slot, code) in [
            (52i32, 144i32),
            (53, 145),
            (54, 146),
            (55, 301),
            (56, 302),
            (57, 303),
        ] {
            world.systems.set_number(slot, code);
        }
        // Sys[119] (`9_000_119`): native WOLF `base_draw_scale` (`GamePro.exe` `0xa3df5a..0xa3e1b8`):
        // starts at `cfg[32]` (`1..=3`, or `cfg[21]` on 2.20+) and promotes to `2` on `320x240`
        // (matching `resolve_rich_text_cursor_scale` so 3.x basic-system `\ax[w * Sys[119]]\n<R>`
        // layouts divide cleanly back to logical width `w`).
        world.systems.set_number(119, native_draw_scale as i32);
        // Native WOLF boot defaults for `Sys[5]`/`Sys[6]` (pause cursor) and `Sys[26]`/`Sys[27]`
        // (choice window X/Y margins on `eff_ver >= 230`, IDA `sub_949380`).
        world.systems.set_number(5, world.default_ui_coord(5));
        world.systems.set_number(6, world.default_ui_coord(6));
        let default_choice_margin = world.default_choice_margin(native_draw_scale);
        world.systems.set_number(26, default_choice_margin);
        world.systems.set_number(27, default_choice_margin);
        // Native text spacing & squeeze from Game.dat configuration[10], [11], and [35] (native_services.rs:35-50).
        // On WOLF 2.20 (`cfg.len() < 36`), `cfg[35]` is absent and native `spacing_scale` defaults to `tile_size.min(32)`.
        if let Some(&squeeze_byte) = game_config.configuration.get(10) {
            world.default_char_spacing_squeeze = i32::from(squeeze_byte as i8);
        }
        if let Some(&spacing_byte) = game_config.configuration.get(11) {
            world.default_line_spacing = i32::from(spacing_byte as i8);
        }
        world.spacing_scale = resolve_spacing_scale(&game_config);
        world.systems.set_number(129, 100);
        world.systems.set_number(130, 100);
        // Read-only `Game.dat` config getters (`Sys[155..=160]`): event dirs, step mode,
        // char squeeze, message line spacing, choice line spacing, collision layer limit.
        sync_readonly_config_sys_vars(&mut world, &game_config);
        apply_game_ini_audio_mask(&mut world, game_ini.se_and_bgm);

        load_database_pair(
            assets,
            &mut world,
            DatabaseKind::System,
            "BasicData/SysDatabase.dat",
            "BasicData/SysDatabase.project",
            true,
            &parse_opts,
        )?;
        load_database_pair(
            assets,
            &mut world,
            DatabaseKind::User,
            "BasicData/DataBase.dat",
            "BasicData/DataBase.project",
            false,
            &parse_opts,
        )?;
        load_database_pair(
            assets,
            &mut world,
            DatabaseKind::Mutable,
            "BasicData/CDataBase.dat",
            "BasicData/CDataBase.project",
            false,
            &parse_opts,
        )?;
        world.databases.freeze_boot_static_baseline();
        let boot_static_databases = world.databases.boot_static_baseline();
        world.icon_table = load_encoded_icon_table(assets);

        // 4. Parse CommonEvent.dat and build direct-AST ProgramLibrary
        let mut library = ProgramLibrary::new();
        if assets.exists("BasicData/CommonEvent.dat") {
            let raw_ce_bytes = assets.read_bytes("BasicData/CommonEvent.dat")?;
            let ce_bytes = unprotect_basic_data(&raw_ce_bytes, BasicDataKind::CommonEvent)
                .map_err(|source| EngineError::Vfs {
                    path: "BasicData/CommonEvent.dat".into(),
                    source,
                })?;
            let parsed_ce = parse_common_events(&ce_bytes, &parse_opts).map_err(|source| {
                EngineError::Data {
                    path: "BasicData/CommonEvent.dat".into(),
                    source,
                }
            })?;
            for ce in &parsed_ce.value.events {
                world
                    .common_event_names
                    .insert(ce.id, ce.name.as_str().to_owned());
            }
            library.register_common_events(&parsed_ce.value);
        }

        // 5. Parse TileSetData.dat
        let raw_ts_bytes = assets.read_bytes("BasicData/TileSetData.dat")?;
        let ts_bytes =
            unprotect_basic_data(&raw_ts_bytes, BasicDataKind::TileSetData).map_err(|source| {
                EngineError::Vfs {
                    path: "BasicData/TileSetData.dat".into(),
                    source,
                }
            })?;
        let tilesets =
            parse_tilesets(&ts_bytes, &parse_opts).map_err(|source| EngineError::Data {
                path: "BasicData/TileSetData.dat".into(),
                source,
            })?;

        // 6. Initialize VM, PictureManager, AudioController
        let mut vm = Vm::new(VmConfig {
            execution_mode: config.execution_mode,
            instruction_budget_per_tick: config.instruction_budget_per_tick,
            ..VmConfig::default()
        });
        vm.set_frame_step(frame_step);
        let mut pictures = PictureManager::new(viewport[0], viewport[1])?;
        pictures.set_base_screen_scale(base_screen_scale);
        pictures.set_allow_text_picture_rotation(
            game_config.is_utf8
                || game_config
                    .native_version_word()
                    .is_some_and(|ver| ver >= 230),
        );
        pictures.set_snap_text_coords(game_config.configuration.get(14).copied().unwrap_or(0) >= 1);
        let mut audio =
            AudioController::with_zero_is_default(game_config.audio_zero_volume_is_default());
        audio.sync_master_volumes(&world)?;
        audio.sync_to_world(&mut world);

        let stuck_detect_ticks = config.stuck_detect_ticks;
        let mut engine = Self {
            config,
            game_config,
            game_ini,
            game_identity,
            viewport,
            render_scale,
            tilesets,
            library,
            world,
            boot_static_databases,
            vm,
            scene: None,
            pictures,
            audio,
            tick_count: 0,
            exit_requested: false,
            return_to_title_requested: false,
            frame_step,
            last_host_pointer_pos: Some([0, 0]),
            prev_confirm_down: false,
            ui_text_revision: 1,
            last_message_visible: String::new(),
            last_choice_signature: Vec::new(),
            save_read_cache: SaveReadCache::new(),
            stuck_detector: StuckDetector::new(stuck_detect_ticks),
        };

        // 7. Resolve initial startup map + start coordinates from SysDB type 7 & load map
        if let Ok((map_id, start_tile)) = resolve_initial_position(&engine.world) {
            engine.load_map(map_id, [start_tile[0] * 2, start_tile[1] * 2], None, assets)?;
        }

        Ok(engine)
    }

    /// Updates an active video picture's pixel dimensions and advances its frame counter.
    ///
    /// Returns `Some(frame_index)` when `picture_id` is currently a video picture, or `None` if
    /// the slot was closed or replaced before the decoded frame arrived.
    pub fn update_video_frame(&mut self, picture_id: i32, size: [u32; 2]) -> Option<u64> {
        self.pictures.update_video_frame(picture_id, size)
    }

    /// Reboots the engine back to the initial title state (`op=174` ReturnToTitle), preserving
    /// `self.config` and `self.render_scale` while cleanly resetting world state, VM fibers,
    /// map scene, pictures, audio controller, save-read cache, and `tick_count`.
    pub fn reset_to_title(
        &mut self,
        assets: &mut dyn AssetHost,
        saves: &mut dyn SaveStore,
    ) -> Result<(), EngineError> {
        let mut boot_cfg = self.config.clone();
        boot_cfg.render_scale = Some(self.render_scale);
        let mut fresh = Self::boot(assets, saves, boot_cfg)?;
        fresh.config.render_scale = self.config.render_scale;
        // Sys[120] (`ﾘｾｯﾄ履歴`): `0` fresh boot, `2` returned via `[タイトル画面へ]` (`op=174`).
        fresh.world.systems.set_number(120, 2);
        *self = fresh;
        Ok(())
    }

    /// Loads `map_id` from `assets`, swaps map-scoped event variables, registers map event pages,
    /// constructs [`MapScene`], centers camera, and triggers automatic map BGM/BGS.
    pub fn load_map(
        &mut self,
        map_id: u32,
        start_half_tiles: [i32; 2],
        direction: Option<i16>,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        let map_path = resolve_map_path(&self.world, map_id)?;
        let raw_map_bytes = assets.read_bytes(&map_path)?;
        let map_bytes = unprotect_map_data(&raw_map_bytes);
        let parsed = parse_map(&map_bytes, &ParseOptions::default()).map_err(|source| {
            EngineError::Data {
                path: map_path.clone(),
                source,
            }
        })?;
        let map = parsed.value;
        let tileset = self
            .tilesets
            .tilesets
            .get(map.tileset as usize)
            .cloned()
            .ok_or_else(|| {
                EngineError::Boot(format!(
                    "map {map_id} references missing tileset {}",
                    map.tileset
                ))
            })?;

        self.world.set_active_map(map_id);
        self.library.register_map_events(map_id, &map);

        let mut scene = MapScene::load(
            map_id,
            &map,
            tileset,
            Some(&self.game_config),
            [
                start_half_tiles[0].div_euclid(2),
                start_half_tiles[1].div_euclid(2),
            ],
            &self.world,
        )?;
        // Apply exact half-tile coordinate, carry over persistent player & party visuals across
        // transfers (preserving `201 route 44` / `270` graphics when Game.dat default is empty),
        // and honor any explicit transfer direction override.
        scene.player.position = start_half_tiles;
        let q_scale = (scene.tile_px as i32) * 2;
        scene.player.render_quarters = [
            start_half_tiles[0].saturating_mul(q_scale),
            start_half_tiles[1].saturating_mul(q_scale),
        ];
        if let Some(prev) = self.scene.as_ref() {
            if prev.map_id != map_id {
                self.pictures.mark_map_event_attachments_orphaned();
            }
            scene.carry_over_party_from(prev, start_half_tiles, direction);
        } else if let Some(dir) = direction {
            scene.player.direction = dir;
        }
        let mut parallax = MapParallaxState::load_for_map(
            map_id,
            &self.world,
            self.scene.as_ref().map(|prev| &prev.parallax),
        );
        if !parallax.path.is_empty() {
            if let Ok(dims) = assets.image_dimensions(&parallax.path) {
                parallax.image_size = dims;
            } else if parallax
                .path
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
            {
                let stripped = parallax.path[5..].to_owned();
                if let Ok(dims) = assets.image_dimensions(&stripped) {
                    parallax.path = stripped;
                    parallax.image_size = dims;
                }
            }
        }
        parallax.sync_to_world(&mut self.world);
        scene.parallax = parallax;
        // Native `LoadMap` (`0x4498c0`) never resets foreground Fog; carry over across transfers
        // and reconcile any pending `Sys[61..=65]` / `SysS[31]` writes before rendering.
        let mut fog = self
            .scene
            .as_ref()
            .map(|prev| prev.fog.clone())
            .unwrap_or_default();
        fog.sync_from_world(&mut self.world);
        if !fog.path.is_empty()
            && fog.image_size == [0, 0]
            && let Some((_, dims)) = resolve_fog_image_dimensions(&fog.path, &mut |p| {
                assets.image_dimensions(p).map_err(|e| e.to_string())
            })
        {
            fog.image_size = dims;
        }
        scene.fog = fog;
        scene.set_behavior_version(self.world.effective_behavior_version().max(0) as u16);
        scene.set_char_y_offset(self.world.systems.number(34));
        scene.set_walk_anim_cyclic(
            self.game_config.configuration.get(34).copied().unwrap_or(0) != 0,
        );
        scene.set_map_masked(self.pictures.map_masked());
        scene.sync_autotile_dimensions(|p| assets.image_dimensions(p).map_err(|e| e.to_string()));
        scene.sync_shadows_from_world(&self.world);
        scene.sync_camera_center_offset(&self.world);
        scene.set_scene_zoom(self.pictures.current_scene_zoom());
        scene.update_camera(self.viewport);
        scene.sync_actor_props_to_world(&mut self.world);
        self.scene = Some(scene);

        // Apply SysDB type 0 automatic map audio if audio columns exist
        if let Err(err) = self.audio.apply_map_audio(&self.world, map_id)
            && !matches!(
                err,
                AudioError::World(WorldError::InvalidField { .. } | WorldError::MissingCell(_))
            )
            && self.config.execution_mode == ExecutionMode::Strict
        {
            return Err(EngineError::Audio(err));
        }
        self.audio.sync_to_world(&mut self.world);

        Ok(())
    }

    /// Returns the physical backing framebuffer dimensions `[viewport[0] * render_scale, viewport[1] * render_scale]`.
    pub const fn backing_dimensions(&self) -> [u32; 2] {
        let s = if self.render_scale == 0 {
            1
        } else if self.render_scale > 4 {
            4
        } else {
            self.render_scale
        };
        let w = if self.viewport[0] == 0 {
            1
        } else {
            self.viewport[0]
        };
        let h = if self.viewport[1] == 0 {
            1
        } else {
            self.viewport[1]
        };
        [w.saturating_mul(s), h.saturating_mul(s)]
    }

    /// Updates the internal HiDPI backing framebuffer multiplier (`1..=4`).
    pub fn set_render_scale(&mut self, scale: u32) {
        self.render_scale = scale.clamp(1, 4);
    }

    /// Returns whether this title's WOLF generation persists `126` [`InputPolicy`] inside `220`
    /// save files (`GamePro.exe` `0x958c23`: `save_ver >= 0x8D`, i.e., WOLF 3.30+).
    ///
    /// WOLF 2.x and WOLF 3.0x–3.2x (`save_ver < 0x8D`, e.g., WOLF 3.14 `word[18] == 317`) store
    /// `126` input locks outside the serialized system block (`0x47d2d0`), so `220` Load leaves
    /// live `InputPolicy` untouched.
    pub fn persists_input_policy_in_saves(&self) -> bool {
        if !self.game_config.is_utf8 {
            return false;
        }
        match self
            .game_config
            .native_version_word()
            .filter(|&ver| ver > 0)
        {
            Some(ver) => ver >= 330,
            None => {
                self.game_config.string_count >= 14 || self.game_config.configuration.len() >= 36
            }
        }
    }

    /// Returns WOLF 3.x runtime custom font-family overrides from `SysS[62..=65]`
    /// (`\font[0]`..`\font[3]`), yielding `None` for empty/whitespace-only slots.
    pub fn font_slot_overrides(&self) -> [Option<&str>; 4] {
        let all = self.font_slot_overrides_all();
        [all[0], all[1], all[2], all[3]]
    }

    /// Returns all 5 WOLF 3.x runtime custom font-family overrides (`SysS[62..=65]` + `SysS[67]`
    /// for `\font[0]`..`\font[4]`), yielding `None` for empty/whitespace-only slots.
    pub fn font_slot_overrides_all(&self) -> [Option<&str>; 5] {
        const SLOTS: [i32; 5] = [62, 63, 64, 65, 67];
        std::array::from_fn(|idx| {
            let name = self.world.systems.string(SLOTS[idx]).trim();
            (!name.is_empty()).then_some(name)
        })
    }

    /// Creates a complete deterministic [`EngineSnapshot`] of the live runtime state.
    pub fn create_snapshot(&self) -> EngineSnapshot {
        let (map_id, player_tile) = match &self.scene {
            Some(sc) => (
                sc.map_id,
                [
                    sc.player.position[0].div_euclid(2),
                    sc.player.position[1].div_euclid(2),
                ],
            ),
            None => (self.world.active_map_id.unwrap_or(0), [0, 0]),
        };
        let mut audio = self.audio.clone();
        // Never persist un-drained current-tick AudioCommands into a save snapshot.
        audio.clear_pending_commands();
        let scene = if self.world.systems.number(127) != 0 {
            self.scene.as_ref().map(|sc| {
                let mut stripped = sc.clone();
                stripped.tiles = None;
                stripped
            })
        } else {
            self.scene.clone()
        };
        EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: self.game_identity.clone(),
                map_id,
                tick_count: self.tick_count,
                player_tile,
                variable_patch_only: false,
            },
            world: self.world.clone_for_snapshot(),
            vm: self.vm.clone(),
            scene,
            pictures: self.pictures.clone(),
            audio,
        }
    }

    /// Restores the engine from a previously captured [`EngineSnapshot`], re-hydrating static
    /// `System`/`User` database overlays onto the clean boot baseline and re-registering the
    /// restored map's event programs into `self.library`.
    pub fn restore_snapshot(&mut self, snapshot: EngineSnapshot) -> Result<(), EngineError> {
        self.restore_snapshot_with_assets(snapshot, None)
    }

    /// Returns the native `Game.dat cfg[4]` target frame rate (`60 / frame_step`, clamped `15..=60`).
    ///
    /// Hosts must pace [`Self::tick`] calls at this rate (e.g., `33.33 ms` at 30 FPS) because each
    /// engine tick advances internal timers, movement, animations, picture tweens, and audio fades
    /// by `frame_step` 60 Hz sub-steps.
    #[inline]
    pub fn target_fps(&self) -> u32 {
        (60 / self.frame_step.max(1)).clamp(15, 60) as u32
    }

    /// Returns the currently active `op=122 source_mode == 3` interactive text-input session, if any.
    pub fn active_text_input(&self) -> Option<crate::host::ActiveTextInput> {
        self.vm.active_text_input()
    }

    /// Delivers a completed host text-input dialog answer (`Some(text)` = OK, `None` = Cancel).
    pub fn submit_text_input(&mut self, text: Option<String>) {
        self.vm.submit_text_input(text);
    }

    /// Appends UTF-8 typed characters (`\x08` = Backspace, `\n`/`\r` = Enter) into an active
    /// `op=122 source_mode == 3` text-input session.
    pub fn push_typed_text(&mut self, text: &str) {
        self.vm.push_typed_text(text);
    }

    /// Restores the engine from `snapshot`, clearing active VM fibers & reservations per official
    /// WOLF `220` Load semantics so Save-Menu call stacks never resume on top of the loaded map
    /// while allowing auto/parallel events on the restored map to respawn naturally.
    pub fn restore_snapshot_with_assets(
        &mut self,
        mut snapshot: EngineSnapshot,
        assets: Option<&mut dyn AssetHost>,
    ) -> Result<(), EngineError> {
        if !self.game_identity.is_empty()
            && !snapshot.header.game_identity.is_empty()
            && snapshot.header.game_identity != self.game_identity
        {
            return Err(EngineError::Save(SaveError::MissingOrForeignSlot(
                snapshot.header.game_identity,
            )));
        }
        snapshot
            .world
            .databases
            .hydrate_from_boot_static(&self.boot_static_databases);
        let prev_input_policy = self.vm.input_policy;
        let prev_icon_table = std::mem::take(&mut self.world.icon_table);
        let prev_common_event_names = std::mem::take(&mut self.world.common_event_names);
        let persists_input_policy = self.persists_input_policy_in_saves();
        self.save_read_cache.clear();
        self.stuck_detector.reset();
        self.tick_count = snapshot.header.tick_count;
        self.world = snapshot.world;
        self.world.icon_table = prev_icon_table;
        self.world.common_event_names = prev_common_event_names;
        let base_screen_scale = resolve_base_screen_scale(&self.game_config);
        let native_draw_scale =
            resolve_rich_text_cursor_scale(self.viewport, base_screen_scale).max(1);
        self.world.systems.set_number(119, native_draw_scale);
        if let Some(&squeeze_byte) = self.game_config.configuration.get(10) {
            self.world.default_char_spacing_squeeze = i32::from(squeeze_byte as i8);
        }
        self.world.spacing_scale = resolve_spacing_scale(&self.game_config);
        self.world.game_language_id = resolve_game_language_id(&self.game_config);
        self.world.is_utf8 = self.game_config.is_utf8;
        self.world.db_250_type_coercion = self
            .game_config
            .configuration
            .get(37)
            .copied()
            .is_some_and(|b| (b as i8) >= 1);
        self.world.numpad_diagonal_enabled =
            self.game_config.configuration.get(40).copied().unwrap_or(0) == 1;
        sync_readonly_config_sys_vars(&mut self.world, &self.game_config);
        self.vm = snapshot.vm;
        self.vm.set_frame_step(self.frame_step);
        self.last_host_pointer_pos = Some([0, 0]);
        if !persists_input_policy {
            // WOLF 2.x–3.2x (`save_ver < 0x8D`, `GamePro.exe` `0x47d2d0`): `220` Save/Load never
            // persists `126` input locks (e.g. Save-Menu `126 [0x2F7]` right before `220 [0, slot]`),
            // so keep the live `InputPolicy` untouched on load.
            self.vm.input_policy = prev_input_policy;
        }
        // Official WOLF spec: loading a save restores map/world/pictures/audio/scene state
        // cleanly without resuming mid-event Save-Menu fibers; reset Sys[12]=0, Sys[13]=0,
        // Sys[20]=-1 so auto/parallel CEs & map events respawn naturally on live gameplay.
        self.vm.clear_for_game_load();
        self.vm
            .sync_ui_and_event_status(&mut self.world, true, true);
        let prev_pictures = std::mem::replace(&mut self.pictures, snapshot.pictures);
        self.pictures.ensure_monotonic_revisions(&prev_pictures);
        self.pictures
            .set_base_screen_scale(prev_pictures.base_screen_scale());
        self.pictures.set_allow_text_picture_rotation(
            self.game_config.is_utf8
                || self
                    .game_config
                    .native_version_word()
                    .is_some_and(|ver| ver >= 230),
        );
        self.pictures.set_snap_text_coords(
            self.game_config.configuration.get(14).copied().unwrap_or(0) >= 1,
        );
        let prev_audio = std::mem::replace(&mut self.audio, snapshot.audio);
        self.audio
            .set_zero_is_default(self.game_config.audio_zero_volume_is_default());
        self.audio.emit_restore_sync_commands(&prev_audio);
        self.scene = snapshot.scene;
        if let Some(sc) = self.scene.as_mut() {
            sc.waited_actors.clear();
            sc.set_behavior_version(self.world.effective_behavior_version().max(0) as u16);
            sc.set_char_y_offset(self.world.systems.number(34));
            sc.set_walk_anim_cyclic(
                self.game_config.configuration.get(34).copied().unwrap_or(0) != 0,
            );
            sc.set_map_masked(self.pictures.map_masked());
        }
        self.exit_requested = false;
        self.return_to_title_requested = false;
        self.ui_text_revision = self.ui_text_revision.saturating_add(1);
        self.last_message_visible.clear();
        self.last_choice_signature.clear();

        // Re-register all pages of the restored map's events into `self.library` so subsequent
        // triggers and auto/parallel map events on that map run immediately after restore.
        if let Some(sc) = &self.scene {
            let map_id = sc.map_id;
            for (&event_id, rt) in &sc.events {
                for (page_index, page) in rt.event.pages.iter().enumerate() {
                    let id = ProgramId::MapPage {
                        map_id,
                        event_id,
                        page_index,
                    };
                    let label = format!("map/{map_id}/event/{event_id}/page/{page_index}");
                    self.library
                        .register_program(id, label, page.commands.clone());
                }
            }
        }
        if let Some(assets) = assets {
            // `Sys[127]` (`Mapﾀｲﾙ非ｾｰﾌﾞﾌﾗｸﾞ`): snapshots saved with `Sys[127] != 0` omit map
            // tile grids (`scene.tiles == None`), so rehydrate fresh map tiles from `.mps` on load.
            if let Some(map_id) = self
                .scene
                .as_ref()
                .filter(|sc| sc.tiles.is_none())
                .map(|sc| sc.map_id)
                && let Ok(map_path) = resolve_map_path(&self.world, map_id)
                && let Ok(raw_map_bytes) = assets.read_bytes(&map_path)
            {
                let map_bytes = unprotect_map_data(&raw_map_bytes);
                if let Ok(parsed) = parse_map(&map_bytes, &ParseOptions::default())
                    && let Some(sc) = self.scene.as_mut()
                {
                    sc.tiles = parsed.value.tiles;
                }
            }
            if let Some(sc) = self.scene.as_mut() {
                sc.sync_autotile_dimensions(|p| {
                    assets.image_dimensions(p).map_err(|e| e.to_string())
                });
            }
            self.ensure_fiber_map_programs_loaded(assets)?;
        }
        Ok(())
    }

    /// Records the previous completed frame's logic/update and draw/render durations in microseconds
    /// for `op=124 0x3000` selectors `34` and `35` (0.1 ms units = `us / 100`).
    pub fn set_prev_frame_timings_us(&mut self, logic_us: i32, draw_us: i32) {
        self.vm.set_prev_frame_timings_us(logic_us, draw_us);
    }

    /// Returns a diagnostic snapshot of every active VM fiber's location and wait condition.
    pub fn wait_trace_snapshot(&self) -> Vec<crate::vm::FiberWaitTrace> {
        self.vm.wait_trace_snapshot()
    }

    /// Loads and registers map event programs for any suspended cross-map `ProgramId::MapPage`
    /// frames on active VM fibers that are not yet present in `self.library`.
    fn ensure_fiber_map_programs_loaded(
        &mut self,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        let missing_maps = self.vm.missing_fiber_map_ids(&self.library);
        for map_id in missing_maps {
            let map_path = resolve_map_path(&self.world, map_id)?;
            let raw_map_bytes = assets.read_bytes(&map_path)?;
            let map_bytes = unprotect_map_data(&raw_map_bytes);
            let parsed = parse_map(&map_bytes, &ParseOptions::default()).map_err(|source| {
                EngineError::Data {
                    path: map_path,
                    source,
                }
            })?;
            self.library.register_map_events(map_id, &parsed.value);
        }
        Ok(())
    }

    /// Restores engine state directly from a [`SaveSlotRef`] inside `saves`.
    pub fn load_from_save_slot(
        &mut self,
        saves: &dyn SaveStore,
        target: &SaveSlotRef,
    ) -> Result<(), EngineError> {
        let snapshot = load_snapshot(saves, target, &self.game_identity)?
            .ok_or_else(|| SaveError::MissingOrForeignSlot(target.canonical_path()))?;
        self.restore_snapshot(snapshot)
    }

    /// Restores engine state directly from a [`SaveSlotRef`] inside `saves`, eagerly loading
    /// any cross-map caller event programs referenced by restored VM fibers from `assets`.
    pub fn load_from_save_slot_with_assets(
        &mut self,
        saves: &dyn SaveStore,
        target: &SaveSlotRef,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        let snapshot = load_snapshot(saves, target, &self.game_identity)?
            .ok_or_else(|| SaveError::MissingOrForeignSlot(target.canonical_path()))?;
        self.restore_snapshot_with_assets(snapshot, Some(assets))
    }

    /// Executes one deterministic 60Hz frame tick using `assets.measure_text` (or proportional
    /// fallback) for rich-text layout.
    pub fn step_tick(
        &mut self,
        input: &InputState,
        assets: &mut dyn AssetHost,
        saves: &mut dyn SaveStore,
    ) -> Result<TickOutput, EngineError> {
        self.step_tick_with_metrics(input, assets, saves, None)
    }

    /// Executes one deterministic 60Hz frame tick with an explicit [`TextMetricsProvider`]
    /// (e.g., `wolf-media::FontBank`) for pixel-accurate rich-text layout and box sizing.
    pub fn step_tick_with_metrics(
        &mut self,
        input: &InputState,
        assets: &mut dyn AssetHost,
        saves: &mut dyn SaveStore,
        mut text_metrics: Option<&mut dyn TextMetricsProvider>,
    ) -> Result<TickOutput, EngineError> {
        self.tick_count = self.tick_count.saturating_add(1);
        let step_i32 = self.frame_step.max(1);
        let step = step_i32 as u64;
        // Sys[28] (`9_000_028`, IDA `0x14AD598`): writable elapsed frame counter incremented in
        // place `(cur + 1) % 10_000_000` each frame so script writes take effect.
        let next_frame_counter =
            (self.world.systems.number(28).wrapping_add(1)).rem_euclid(10_000_000);
        self.world.systems.set_number(28, next_frame_counter);
        // Sys[29] (`9_000_029`): play time in seconds; Sys[30] (`9_000_030`): play time in ms
        // (advancing in deterministic lockstep with `frame_step` while preserving resets/saves).
        let prev_frames = self.tick_count.saturating_sub(1).saturating_mul(step);
        let cur_frames = self.tick_count.saturating_mul(step);
        let prev_elapsed_ms = (prev_frames.saturating_mul(1000)) / 60;
        let cur_elapsed_ms = (cur_frames.saturating_mul(1000)) / 60;
        let prev_secs = prev_frames / 60;
        let cur_secs = cur_frames / 60;
        if cur_secs > prev_secs {
            let play_secs = self.world.systems.number(29);
            self.world
                .systems
                .set_number(29, play_secs.saturating_add((cur_secs - prev_secs) as i32));
        }
        let delta_ms = cur_elapsed_ms.saturating_sub(prev_elapsed_ms) as i32;
        let play_ms = self
            .world
            .systems
            .number(30)
            .saturating_add(delta_ms)
            .min(crate::arithmetic::WOLF_INT_MAX);
        self.world.systems.set_number(30, play_ms);
        // Sys[31]/[32]: deterministic target internal/draw FPS (`60 / frame_step`).
        let target_fps = (60 / step_i32).clamp(15, 60);
        self.world.systems.set_number(31, target_fps);
        self.world.systems.set_number(32, target_fps);
        // Sys[71]/[72]: live mouse X/Y in logical viewport coordinates; preserve script writes
        // until the host actually reports a changed pointer coordinate (`SetMousePoint` parity).
        let host_ptr = [
            input.pointer.position[0].round() as i32,
            input.pointer.position[1].round() as i32,
        ];
        if self.last_host_pointer_pos != Some(host_ptr) {
            self.last_host_pointer_pos = Some(host_ptr);
            self.world.script_mouse_override = None;
            self.world.systems.set_number(71, host_ptr[0]);
            self.world.systems.set_number(72, host_ptr[1]);
        }
        // Sys[77..=82]: deterministic calendar/clock derived strictly from frame count (no wall clock).
        self.world.sync_deterministic_clock(cur_frames);
        // Reset `124 0x3000 sel 28` (player/touch-triggered map event ID) at frame start.
        self.vm.set_last_triggered_event_id(-1);
        // Sys[111] (`9_000_111`): game window active/focused flag (`1` when focused, `0` when blocked).
        self.world
            .systems
            .set_number(111, i32::from(!input.blocked));
        // SysS[70] (`9_900_070`, `[読]ゲームパッドの種別`, `GamePro.exe` `0x9d7933`): `"XBOX_360"` when connected, `""` otherwise.
        let pad_type = if input.pad_connected { "XBOX_360" } else { "" };
        if self.world.systems.string(70) != pad_type {
            let _ = self.world.systems.set_string(70, pad_type.to_owned());
        }
        self.audio.sync_to_world(&mut self.world);
        self.world.execution_mode = self.config.execution_mode;
        self.vm.config.execution_mode = self.config.execution_mode;

        let mut diagnostics = Vec::new();

        let eff_confirm_input =
            apply_system_button_bindings(input, &self.world, self.vm.input_policy);
        let confirm_down = !eff_confirm_input.blocked
            && (self
                .vm
                .input_policy
                .effective_logical_buttons(eff_confirm_input.logical.buttons)
                & 0x01)
                != 0;
        let confirm_edge = confirm_down && !self.prev_confirm_down;
        self.prev_confirm_down = confirm_down;

        // Gated `160` (`0x10000`) / black-backdrop transitions pause map & VM simulation
        // until the transition finishes (`wolf-rs` game.rs `vm_blocked()`).
        if !self.pictures.vm_blocked() {
            // 0. Refresh map event pages from the latest world state and run WOLF `A05DB0`
            // priority event scheduling (`211` reserved -> Auto Map -> Auto Common) BEFORE player
            // input & touch triggers so Auto Maps and Auto Commons (e.g. Game Over CEs triggered
            // by a 1-tick `Event Touch` switch, or multi-page `177` movie/ending events) claim
            // `Main` or switch pages immediately even while `177` (`StopNonPic`) pauses movement.
            if let Some(scene) = self.scene.as_mut() {
                scene.reselect_all_pages(&self.world, true)?;
            }
            self.vm
                .schedule_events_for_scene(&self.library, &self.world, self.scene.as_ref())?;

            // 1. Step map scene (unless paused by `177` StopNonPic).
            // `GamePro.exe` `0x4a2dd0..0x4a2e61`, `0x4a3b6c`, `0x4a3c85`:
            // - Active `Main` events and screen transitions UNCONDITIONALLY block direct player
            //   keyboard movement and Decide/Touch triggers (regardless of `op=230`).
            // - `op=230` (`MoveDuringEventOn`, `0x4b8a60`) ONLY allows autonomous non-forced NPC
            //   movement (`move_type = 1/2/3`, `0x4a3da8`) to keep ticking during `Main` events.
            let non_pic_paused = self.vm.is_non_pic_paused();
            let main_active = self.vm.is_main_active();
            let allow_player_control = !non_pic_paused
                && !main_active
                && !self.pictures.transition_blocks_player_control()
                && self.vm.active_message().is_none()
                && self.vm.active_choice().is_none();
            let allow_autonomous_npc_move = !main_active || self.vm.allows_move_during_event();

            let mut triggered: Option<(u32, u32, usize)> = None;
            if let Some(scene) = self.scene.as_mut() {
                scene.set_char_y_offset(self.world.systems.number(34));
                if !non_pic_paused {
                    for _ in 0..step_i32 {
                        let effects = scene.tick_with_options(
                            &mut self.world,
                            self.viewport,
                            Some(&eff_confirm_input),
                            self.vm.input_policy,
                            allow_player_control,
                            allow_autonomous_npc_move,
                        )?;
                        for eff in effects {
                            match eff {
                                SceneEffect::PlayRouteSe(se_row) => {
                                    if let Err(err) = self.audio.play_route_se(&self.world, se_row)
                                        && self.config.execution_mode == ExecutionMode::Strict
                                    {
                                        return Err(EngineError::Audio(err));
                                    }
                                }
                                SceneEffect::EventErased { map_id, event_id } => {
                                    self.vm.cancel_parallel_map_event(map_id, event_id);
                                }
                                SceneEffect::UpdateEventSelfVar { .. }
                                | SceneEffect::TransferRequested(_) => {}
                            }
                        }
                    }
                    if allow_player_control {
                        if confirm_edge
                            && (self.vm.input_policy.player_allows_confirm()
                                || (self.vm.input_policy.simulated_buttons & 0x01) != 0)
                            && let Some(ev) = scene.scan_decide_trigger()
                        {
                            triggered = Some((scene.map_id, ev.event_id, ev.page_index));
                        }
                        if triggered.is_none() {
                            let touches = scene.scan_touch_triggers();
                            let chosen = touches
                                .iter()
                                .find(|ev| {
                                    let prog = ProgramId::MapPage {
                                        map_id: scene.map_id,
                                        event_id: scene.program_event_id_for(ev.event_id),
                                        page_index: ev.page_index,
                                    };
                                    self.library
                                        .get(&prog)
                                        .is_some_and(|p| !p.commands.is_empty())
                                })
                                .or_else(|| touches.first());
                            if let Some(ev) = chosen {
                                triggered = Some((scene.map_id, ev.event_id, ev.page_index));
                            }
                        }
                    }
                    scene.reselect_all_pages(&self.world, true)?;
                }
                // Synchronize live camera offset and actor properties into PictureManager & WorldState before VM tick.
                self.pictures.set_camera_offset(scene.camera.position);
                self.pictures
                    .sync_attached_actor_positions_ext(|aid, ground| {
                        if ground {
                            scene.actor_ground_screen_position(aid)
                        } else {
                            scene.actor_screen_position(aid)
                        }
                    });
                self.world.systems.set_number(104, scene.camera.position[0]);
                self.world.systems.set_number(105, scene.camera.position[1]);
                scene.sync_actor_props_to_world(&mut self.world);
            }

            // Re-run priority scheduling after `scene.tick` / `reselect_all_pages` before spawning
            // any Decide/PlayerTouch/EventTouch trigger onto `Main`.
            self.vm
                .schedule_events_for_scene(&self.library, &self.world, self.scene.as_ref())?;

            if let Some((map_id, event_id, page_index)) = triggered {
                let prog_event_id = self
                    .scene
                    .as_ref()
                    .map_or(event_id, |s| s.program_event_id_for(event_id));
                let prog = ProgramId::MapPage {
                    map_id,
                    event_id: prog_event_id,
                    page_index,
                };
                let has_commands = self
                    .library
                    .get(&prog)
                    .is_some_and(|p| !p.commands.is_empty());
                if has_commands {
                    let ctx = crate::world::VarContext {
                        map_id: Some(map_id),
                        event_id: Some(event_id),
                        common_event: None,
                    };
                    if self
                        .vm
                        .spawn_main_if_idle(prog, ctx, &self.library)?
                        .is_some()
                    {
                        // IDA `kalwud_372` `sub_9FAD60`: `124 0x3000 sel 28` reports the map event
                        // ID started by trigger `0` (Decision), `3` (PlayerTouch), or `4` (EventTouch).
                        self.vm.set_last_triggered_event_id(event_id as i32);
                    }
                } else if !self.vm.is_main_active() {
                    // Command-less Decide/PlayerTouch/EventTouch events (including dynamic
                    // `op=122 0x40200 <<MAKE_EVENT_X=.../TR=2>>` instances without `/COPY=`) still
                    // report their event ID via `124 0x3000 sel 28` so parallel CEs can react.
                    self.vm.set_last_triggered_event_id(event_id as i32);
                }
            }

            // 2. Ensure any cross-map caller programs on restored VM fibers are loaded, then step VM
            if let Some(sc) = self.scene.as_mut() {
                sc.sync_autotile_dimensions(|p| {
                    assets.image_dimensions(p).map_err(|e| e.to_string())
                });
            }
            self.ensure_fiber_map_programs_loaded(assets)?;
            self.save_read_cache.begin_tick();
            let tick_res = {
                let mut subs = VmSubsystems {
                    scene: self.scene.as_mut(),
                    pictures: Some(&mut self.pictures),
                    audio: Some(&mut self.audio),
                    save_store: Some(saves),
                    save_read_cache: Some(&mut self.save_read_cache),
                    assets: Some(assets),
                    text_metrics: match text_metrics {
                        Some(ref mut m) => Some(&mut **m),
                        None => None,
                    },
                    game_identity: &self.game_identity,
                };
                self.vm
                    .tick(&self.library, &mut self.world, input, &mut subs)
            };
            self.save_read_cache.end_tick();
            let report = tick_res?;
            for diag in report.diagnostics {
                push_diagnostic_dedup(&mut diagnostics, diag);
            }

            if self.vm.is_exit_requested() {
                self.exit_requested = true;
            }
            if self.vm.is_return_to_title_requested() {
                self.return_to_title_requested = true;
            }

            // 3. Commit any pending 220 Save / Load request atomically
            if let Some(save_req) = self.vm.take_save_request() {
                match save_req {
                    SaveRequest::Save { target } => {
                        if let SaveSlotRef::Numbered(slot) = target {
                            self.world.systems.set_number(25, slot as i32);
                        }
                        let snapshot = self.create_snapshot();
                        save_snapshot(saves, &target, &snapshot)?;
                        self.save_read_cache.invalidate_slot(&target);
                    }
                    SaveRequest::Load { target } => {
                        if let Some(snapshot) = load_snapshot(saves, &target, &self.game_identity)?
                        {
                            self.restore_snapshot_with_assets(snapshot, Some(assets))?;
                            if let SaveSlotRef::Numbered(slot) = target {
                                self.world.systems.set_number(25, slot as i32);
                            }
                        } else {
                            push_diagnostic_dedup(
                                &mut diagnostics,
                                Diagnostic::new(
                                    DiagnosticSeverity::Warning,
                                    "SAVE_SLOT_MISSING",
                                    format!(
                                        "220 load skipped missing save slot {}",
                                        target.canonical_path()
                                    ),
                                    None,
                                ),
                            );
                        }
                    }
                }
            }

            // 3b. Commit any pending 241 ChipSet tileset switch
            if let Some(scene) = self.scene.as_mut()
                && let Some(new_ts_id) = scene.pending_tileset_id.take()
                && let Some(new_ts) = self.tilesets.tilesets.get(new_ts_id as usize)
            {
                scene.tileset = new_ts.clone();
                scene.tileset_id = new_ts_id;
                scene.sync_autotile_dimensions(|p| {
                    assets.image_dimensions(p).map_err(|e| e.to_string())
                });
            }

            // 4. Commit any pending 130 Map Transfer
            let transfer = self.scene.as_mut().and_then(|s| s.pending_transfer.take());
            if let Some(req) = transfer {
                self.commit_map_transfer(req, assets)?;
            }

            // 5. Reselect map pages so variable mutations from this tick reflect immediately
            if let Some(scene) = self.scene.as_mut() {
                scene.reselect_all_pages(&self.world, true)?;
                scene.parallax.sync_from_world(&mut self.world);
                scene.fog.sync_from_world(&mut self.world);
                if !scene.fog.path.is_empty()
                    && scene.fog.image_size == [0, 0]
                    && let Some((_, dims)) =
                        resolve_fog_image_dimensions(&scene.fog.path, &mut |p| {
                            assets.image_dimensions(p).map_err(|e| e.to_string())
                        })
                {
                    scene.fog.image_size = dims;
                }
                scene.apply_pending_world_writes(&mut self.world);
                scene.set_char_y_offset(self.world.systems.number(34));
                scene.set_map_masked(self.pictures.map_masked());
                scene.sync_shadows_from_world(&self.world);
                scene.sync_camera_center_offset(&self.world);
                scene.set_scene_zoom(self.pictures.current_scene_zoom());
                scene.refresh_camera_position(self.viewport);
                scene.sync_actor_props_to_world(&mut self.world);
                self.pictures.set_camera_offset(scene.camera.position);
                self.pictures
                    .sync_attached_actor_positions_ext(|aid, ground| {
                        if ground {
                            scene.actor_ground_screen_position(aid)
                        } else {
                            scene.actor_screen_position(aid)
                        }
                    });
                self.pictures.set_screen_shake(scene.screen_shake_offset());
                self.world.systems.set_number(104, scene.camera.position[0]);
                self.world.systems.set_number(105, scene.camera.position[1]);
            }
        }

        // 6. Advance pictures/transitions & audio fades (scaled by `cfg[4]` `frame_step`)
        self.pictures.tick(step_i32)?;
        self.audio.sync_master_volumes(&self.world)?;
        for _ in 0..step_i32 {
            self.audio.tick()?;
        }
        self.audio.sync_to_world(&mut self.world);

        // 7. Emit GPU-ready RenderScene (map + actors + pictures + tone/flash/transition + built-in 101/102 UI)
        let active_scene_zoom = self.pictures.current_scene_zoom();
        let (map_quads, camera_pos) = match &self.scene {
            Some(scene) => {
                let quads =
                    scene.emit_draw_quads_with_zoom(self.viewport, active_scene_zoom, |path| {
                        assets.image_dimensions(path).map_err(|e| e.to_string())
                    })?;
                (
                    quads,
                    [
                        scene.camera.position[0] as f32,
                        scene.camera.position[1] as f32,
                    ],
                )
            }
            None => (Vec::new(), [0.0, 0.0]),
        };

        let mut render_scene = self.pictures.emit_render_scene(map_quads)?;
        render_scene.render_scale = self.render_scale;
        render_scene.cursor_visible = self.world.systems.number(74) != 0;
        render_scene.font_weight = self.world.systems.number(125).clamp(1, 10) as u8;
        render_scene.smooth_scaling = self.world.systems.number(140) != 0;
        render_scene.map_smooth_zoom = self.world.systems.number(122) != 0;
        render_scene.premultiplied_alpha =
            self.game_config.configuration.get(38).copied().unwrap_or(0) != 0;
        // Advance `964370` transition completion once the frame has been emitted so completed
        // transitions clear `active` and release `vm_blocked()` / subsequent `161`/`162` calls.
        self.pictures.complete_transition_frame();
        render_scene.camera = camera_pos;
        self.emit_builtin_ui_overlays(&mut render_scene, assets, text_metrics);
        render_scene.sort_quads();

        let audio_commands = self.audio.drain_commands();
        let video_commands = if self.exit_requested || self.return_to_title_requested {
            self.pictures.close_all_videos()
        } else {
            self.pictures.sync_video_commands()
        };
        let active_map_id = self.scene.as_ref().map(|s| s.map_id);
        let stuck_report = self.stuck_detector.observe_tick(
            self.tick_count,
            active_map_id,
            self.vm.fibers(),
            &self.library,
            &self.world,
            self.vm.input_policy,
            input,
            self.vm.prev_input_before_tick(),
            self.vm.main_spawned_this_tick(),
            self.vm.polled_123_edge_this_tick(),
            self.vm.polled_input_device_mask_this_tick(),
            &self.vm.recent_stuck_events(),
            self.pictures.picture_count(),
            &render_scene,
        );
        if let Some(ref rep) = stuck_report {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Warning,
                "STUCK_DETECTED",
                rep.summary_line().to_owned(),
                None,
            ));
        }

        Ok(TickOutput {
            tick: self.tick_count,
            render_scene,
            audio_commands,
            video_commands,
            diagnostics,
            exit_requested: self.exit_requested,
            return_to_title_requested: self.return_to_title_requested,
            active_map_id,
            stuck_report,
        })
    }

    fn commit_map_transfer(
        &mut self,
        req: MapTransferRequest,
        assets: &mut dyn AssetHost,
    ) -> Result<(), EngineError> {
        let same_map = self
            .scene
            .as_ref()
            .is_some_and(|sc| sc.map_id == req.map_id);
        if same_map {
            if let Some(sc) = self.scene.as_mut() {
                sc.update_camera(self.viewport);
            }
            return Ok(());
        }
        let inherited_dir = req
            .direction
            .or_else(|| self.scene.as_ref().map(|s| s.player.direction));
        self.load_map(
            req.map_id,
            [req.x_half_tiles, req.y_half_tiles],
            inherited_dir,
            assets,
        )
    }

    fn emit_builtin_ui_overlays(
        &mut self,
        scene: &mut RenderScene,
        assets: &mut dyn AssetHost,
        mut text_metrics: Option<&mut dyn TextMetricsProvider>,
    ) {
        let active_msg = self.vm.active_message().cloned();
        let active_choice = self.vm.active_choice().cloned();
        if active_msg.is_none() && active_choice.is_none() {
            return;
        }

        let skin = self.resolve_window_skin(assets);
        let palette = self.world.text_color_palette();
        let default_line_spacing = self.world.default_line_spacing;
        let char_spacing_squeeze = self.world.default_char_spacing_squeeze;
        let snap_integer_coords = self.pictures.snap_text_coords();
        let choice_line_spacing =
            i32::from(self.game_config.configuration.get(12).copied().unwrap_or(9));
        let choice_cursor_blend = decode_system_blend_mode(self.world.systems.number(22));
        let spacing_scale = self.world.spacing_scale;
        let [vw, vh] = self.viewport;
        let vw_f = vw as f32;
        let vh_f = vh as f32;
        let margin = 10.0_f32;
        let msg_h = (vh_f * 0.28)
            .clamp(56.0, 180.0)
            .min((vh_f - margin * 2.0).max(24.0));
        let msg_y = (vh_f - msg_h - margin).max(margin);
        let sys1 = self.world.systems.number(1);
        let sys2 = self.world.systems.number(2);
        let sys3 = self.world.systems.number(3);
        let sys4 = self.world.systems.number(4);
        let sys8 = self.world.systems.number(8);
        let show_window_box = self.world.systems.number(14) != 0;
        let default_msg_font = resolve_default_text_font_size(sys8, vh);

        let def_sys1 = self.world.default_ui_coord(1);
        let def_sys2 = self.world.default_ui_coord(2);
        let def_sys3 = self.world.default_ui_coord(3);
        let def_sys4 = self.world.default_ui_coord(4);

        if let Some(msg) = active_msg {
            let visible = msg.visible_text();
            if visible != self.last_message_visible {
                self.last_message_visible = visible.clone();
                self.ui_text_revision = self.ui_text_revision.saturating_add(1);
            }
            let rev = self.ui_text_revision;
            let custom_x = sys1 != 0 && sys1 != def_sys1;
            let custom_y = sys2 != 0 && sys2 != def_sys2;
            let has_custom_pos = custom_x || custom_y;
            let offscreen = (custom_x && (sys1 < 0 || sys1 >= vw as i32))
                || (custom_y && (sys2 < 0 || sys2 >= vh as i32));
            // GamePro.exe `0x97578d..0x9757af`: hide built-in `101` window & text while `Sys[10]`
            // opening wait ticks remain (`msg.opening_wait_ticks > 0`).
            if !offscreen && msg.opening_wait_ticks == 0 {
                let pad = 12.0_f32;
                let box_rect = [margin, msg_y, (vw_f - margin * 2.0).max(32.0), msg_h];
                if !has_custom_pos && show_window_box {
                    emit_ui_window_box(
                        &mut scene.quads,
                        900_000,
                        box_rect,
                        skin.as_ref().map(|(p, s)| (p.as_str(), *s)),
                    );
                }

                // For custom-positioned windows (`Sys[1]`/`Sys[2]`), omit empty text quads while
                // 0 characters are revealed (e.g. frame 0 or leading `\w[]`/`\|`/`\.` waits).
                if !has_custom_pos || !visible.is_empty() {
                    let (text_x, text_y, max_w, max_h) = if has_custom_pos {
                        let tx = if sys1 != 0 { sys1 as f32 } else { margin + pad };
                        let ty = if sys2 != 0 { sys2 as f32 } else { msg_y + pad };
                        (
                            tx,
                            ty,
                            (vw_f - tx - 8.0).max(16.0),
                            (vh_f - ty - 4.0).max(16.0),
                        )
                    } else {
                        (
                            box_rect[0] + pad,
                            box_rect[1] + pad,
                            (box_rect[2] - pad * 2.0).max(8.0),
                            (box_rect[3] - pad * 2.0).max(8.0),
                        )
                    };
                    let progressive = !msg.is_fully_revealed();
                    let eff_ver = self.world.effective_behavior_version();
                    let reset_line_height_on_ay = eff_ver == 0 || eff_ver >= 220;
                    let skip_leading_newline = eff_ver > 0 && eff_ver <= 202;
                    let mut metrics = AssetBackedTextMetrics {
                        assets: Some(assets),
                        text_metrics: match text_metrics {
                            Some(ref mut m) => Some(&mut **m),
                            None => None,
                        },
                        icon_table: Some(&self.world.icon_table),
                    };
                    let shadow_offset = self.world.systems.number(21).clamp(-8, 8);
                    let ruby_font_size = self.world.systems.number(23).clamp(0, 999) as u32;
                    let (runs, canvas_size, font_size, text_pad) = if let Ok(layout) =
                        layout_rich_text_lenient(
                            &msg.expanded_text,
                            LayoutOptions {
                                default_font_size: default_msg_font,
                                ruby_font_size,
                                default_line_spacing,
                                spacing_scale,
                                progressive,
                                reset_line_height_on_ay,
                                cursor_scale: resolve_rich_text_cursor_scale(
                                    self.viewport,
                                    self.pictures.base_screen_scale(),
                                ),
                                char_spacing_squeeze,
                                snap_integer_coords,
                                skip_leading_newline,
                            },
                            &mut metrics,
                        ) {
                        let laid =
                            layout_to_overlay_runs_padded(&layout, &palette, 0, shadow_offset);
                        let visible_limit = progressive.then(|| msg.visible_run_count());
                        let (shadowed, _, primary_fs) = merge_visible_overlay_runs_with_shadows(
                            &laid.runs,
                            &laid.run_shadows,
                            visible_limit,
                            default_msg_font,
                            shadow_offset,
                        );
                        let raw_size = laid.canvas_size;
                        let limit_w = (max_w + laid.pad[0] as f32).round().max(1.0) as u32;
                        let limit_h = (max_h + laid.pad[1] as f32).round().max(1.0) as u32;
                        let (cw, ch) = if has_custom_pos {
                            (
                                raw_size[0].min(limit_w).clamp(1, 4096),
                                raw_size[1].min(limit_h).clamp(1, 4096),
                            )
                        } else {
                            (
                                raw_size[0].max(max_w.round() as u32).min(4096),
                                raw_size[1].max(max_h.round() as u32).min(4096),
                            )
                        };
                        (shadowed, [cw, ch], primary_fs, laid.pad)
                    } else {
                        (
                            Vec::new(),
                            [max_w.round().max(1.0) as u32, max_h.round().max(1.0) as u32],
                            default_msg_font,
                            [0, 0],
                        )
                    };
                    let rect_max_w = (max_w + text_pad[0] as f32).max(1.0);
                    let rect_max_h = (max_h + text_pad[1] as f32).max(1.0);
                    let text_rect = snap_text_overlay_rect(
                        [
                            text_x - text_pad[0] as f32,
                            text_y - text_pad[1] as f32,
                            (canvas_size[0] as f32).min(rect_max_w).max(1.0),
                            (canvas_size[1] as f32).min(rect_max_h).max(1.0),
                        ],
                        snap_integer_coords,
                    );
                    let overlay_canvas = [
                        text_rect[2].round().max(1.0) as u32,
                        text_rect[3].round().max(1.0) as u32,
                    ];
                    scene.quads.push(DrawQuad {
                        layer: RenderLayer::UiPicture(900_010),
                        texture: TextureRef::DynamicText {
                            picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                            revision: rev,
                        },
                        uv: UvRect::FULL,
                        geometry: QuadGeometry::Rect {
                            x: text_rect[0],
                            y: text_rect[1],
                            width: text_rect[2],
                            height: text_rect[3],
                        },
                        rotation: 0.0,
                        opacity: 255,
                        rgb_tint: [0, 0, 0],
                        blend: BlendMode::Normal,
                        masked: false,
                    });
                    scene.text_overlays.push(DynamicTextOverlay {
                        picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                        revision: rev,
                        text: visible,
                        rect: text_rect,
                        canvas_size: overlay_canvas,
                        font_size,
                        color: [255, 255, 255, 255],
                        runs,
                    });
                }

                // Animated `op=101` message pause cursor from `SysDB[10][0]` (`Text_Pause.png`,
                // IDA `sub_9619C0`/`sub_961FA0`), falling back to a subtle blinking caret inside
                // the default fallback window only when no `SysDB[10][0]` asset resolves.
                if active_choice.is_none() && (msg.is_fully_revealed() || msg.waiting_for_confirm) {
                    if let Some((pause_path, dims, v_divs)) = self.resolve_pause_cursor_skin(assets)
                    {
                        let v_divs = v_divs.max(1);
                        let frame_idx = ((self.tick_count / 5) % u64::from(v_divs)) as u32;
                        let frame_w = dims[0] as f32;
                        let frame_h = (dims[1] / v_divs).max(1) as f32;
                        let sys5 = self.world.systems.number(5);
                        let sys6 = self.world.systems.number(6);
                        let on_screen = sys5 >= -(frame_w as i32)
                            && sys5 < (vw as i32).saturating_add(frame_w as i32);
                        if on_screen {
                            let px = sys5 as f32 - (frame_w * 0.5).floor();
                            let tile_f = self.world.systems.number(118).max(1) as f32;
                            let max_py = (vh as i32 - (frame_h as i32 / 2)).max(0);
                            let py = if sys2 == -1 {
                                (tile_f * 14.2).floor()
                            } else {
                                (sys2 + sys6).clamp(0, max_py) as f32
                            };
                            let v_min = frame_idx as f32 / v_divs as f32;
                            let v_max = (frame_idx + 1) as f32 / v_divs as f32;
                            scene.quads.push(DrawQuad {
                                layer: RenderLayer::UiPicture(900_015),
                                texture: TextureRef::ImagePath(pause_path),
                                uv: UvRect {
                                    u_min: 0.0,
                                    v_min,
                                    u_max: 1.0,
                                    v_max,
                                },
                                geometry: QuadGeometry::Rect {
                                    x: px,
                                    y: py,
                                    width: frame_w,
                                    height: frame_h,
                                },
                                rotation: 0.0,
                                opacity: 255,
                                rgb_tint: [0, 0, 0],
                                blend: BlendMode::Normal,
                                masked: false,
                            });
                        }
                    } else if !has_custom_pos && (self.tick_count / 20).is_multiple_of(2) {
                        scene.quads.push(DrawQuad {
                            layer: RenderLayer::UiPicture(900_015),
                            texture: TextureRef::SolidWhite,
                            uv: UvRect::FULL,
                            geometry: QuadGeometry::Rect {
                                x: box_rect[0] + box_rect[2] - 18.0,
                                y: box_rect[1] + box_rect[3] - 14.0,
                                width: 8.0,
                                height: 6.0,
                            },
                            rotation: 0.0,
                            opacity: 230,
                            rgb_tint: [0, 0, -40],
                            blend: BlendMode::Normal,
                            masked: false,
                        });
                    }
                }
            }
        }

        if let Some(choice) = active_choice {
            if choice.options != self.last_choice_signature {
                self.last_choice_signature = choice.options.clone();
                self.ui_text_revision = self.ui_text_revision.saturating_add(1);
            }
            let rev = self.ui_text_revision;
            let eff_ver = self.world.effective_behavior_version();
            let reset_line_height_on_ay = eff_ver == 0 || eff_ver >= 220;
            let skip_leading_newline = eff_ver > 0 && eff_ver <= 202;
            let cursor_skin = self.resolve_cursor_skin(assets);
            let mut metrics = AssetBackedTextMetrics {
                assets: Some(assets),
                text_metrics,
                icon_table: Some(&self.world.icon_table),
            };
            let shadow_offset = self.world.systems.number(21).clamp(-8, 8);
            let ruby_font_size = self.world.systems.number(23).clamp(0, 999) as u32;
            let sys_choice_margin = [self.world.systems.number(26), self.world.systems.number(27)];
            let choice_rects = emit_choice_overlay_with_margins(
                scene,
                &choice,
                rev,
                self.viewport,
                self.vm.active_message().is_some(),
                msg_y,
                [sys3, sys4],
                [def_sys3, def_sys4],
                default_msg_font,
                ruby_font_size,
                show_window_box,
                skin.as_ref().map(|(p, s)| (p.as_str(), *s)),
                cursor_skin.as_ref().map(|(p, s)| (p.as_str(), *s)),
                &palette,
                default_line_spacing,
                spacing_scale,
                reset_line_height_on_ay,
                skip_leading_newline,
                shadow_offset,
                self.pictures.base_screen_scale(),
                choice_line_spacing,
                choice_cursor_blend,
                char_spacing_squeeze,
                snap_integer_coords,
                eff_ver,
                sys_choice_margin,
                &mut metrics,
            );
            self.vm.set_choice_row_rects(choice_rects);
        } else {
            self.vm.set_choice_row_rects(Vec::new());
        }
    }

    fn resolve_window_skin(&self, assets: &mut dyn AssetHost) -> Option<(String, [u32; 2])> {
        if let Some(path) = self.config.window_skin_path.as_deref()
            && let Some(resolved) = resolve_asset_skin_path(assets, path)
        {
            return Some(resolved);
        }
        // Native WOLF default window skin: `SysDB[10][1]` field 0 (`SystemFile/WindowBase.png`).
        if let Ok(db_path) = self.world.databases.read_text(DatabaseAddress {
            kind: DatabaseKind::System,
            type_id: 10,
            row: 1,
            field: 0,
        }) && let Some(resolved) = resolve_asset_skin_path(assets, &db_path)
        {
            return Some(resolved);
        }
        None
    }

    fn resolve_pause_cursor_skin(
        &self,
        assets: &mut dyn AssetHost,
    ) -> Option<(String, [u32; 2], u32)> {
        // Native WOLF message pause cursor (`SysDB[10][0]`: field 0 = path, field 1 = vertical
        // animation frame count; IDA `sub_9619C0`/`sub_961FA0`).
        let db_path = self
            .world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 10,
                row: 0,
                field: 0,
            })
            .ok()?;
        let (path, dims) = resolve_asset_skin_path(assets, &db_path)?;
        let v_divs = self
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 10,
                row: 0,
                field: 1,
            })
            .ok()
            .filter(|&v| v >= 1)
            .unwrap_or(1) as u32;
        Some((path, dims, v_divs))
    }

    fn resolve_cursor_skin(&self, assets: &mut dyn AssetHost) -> Option<(String, [u32; 2])> {
        // Native WOLF choice cursor 9-slice skin: `SysDB[10][2]` field 0 (`SystemFile/CursorBase.png`).
        if let Ok(db_path) = self.world.databases.read_text(DatabaseAddress {
            kind: DatabaseKind::System,
            type_id: 10,
            row: 2,
            field: 0,
        }) && let Some(resolved) = resolve_asset_skin_path(assets, &db_path)
        {
            return Some(resolved);
        }
        None
    }
}

fn resolve_asset_skin_path(assets: &mut dyn AssetHost, raw: &str) -> Option<(String, [u32; 2])> {
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty()
        || normalized.starts_with('/')
        || normalized.contains(':')
        || normalized.contains('\0')
        || normalized.split('/').any(|p| p == "..")
    {
        return None;
    }
    if let Ok(dims) = assets.image_dimensions(&normalized)
        && dims[0] > 0
        && dims[1] > 0
    {
        return Some((normalized, dims));
    }
    if normalized
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
    {
        let stripped = normalized[5..].to_owned();
        if let Ok(dims) = assets.image_dimensions(&stripped)
            && dims[0] > 0
            && dims[1] > 0
        {
            return Some((stripped, dims));
        }
    }
    None
}

fn resolve_spacing_scale(game_config: &GameConfig) -> i32 {
    if let Some(&mode_byte) = game_config.configuration.get(35) {
        let mode = mode_byte as i8;
        if mode > 0 {
            32
        } else if mode < 0 {
            0
        } else {
            i32::from(game_config.tile_size().unwrap_or(32).min(32))
        }
    } else {
        // WOLF 2.20 (`cfg.len() < 36`): `cfg[35]` is absent -> scale line spacing by `tile_size.min(32)`.
        i32::from(game_config.tile_size().unwrap_or(32).min(32))
    }
}

fn resolve_game_language_id(game_config: &GameConfig) -> i32 {
    // IDA `kalwud_exe/Game.exe` `0x9FDBB9`: `Game.dat cfg[17]` mapped via `[1, 1, 6, 5, 4, 2, 3]`
    // (`1`=JP, `2`=EN, `3`=Other, `4`=zh-CN, `5`=zh-TW, `6`=KO; default `1`).
    const MAP: [i32; 7] = [1, 1, 6, 5, 4, 2, 3];
    let Some(&byte) = game_config.configuration.get(17) else {
        return 1;
    };
    let v = (byte as i8).rem_euclid(100) as usize;
    MAP.get(v).copied().unwrap_or(1)
}

fn resolve_frame_step(game_config: &GameConfig) -> i32 {
    // `Game.dat cfg[4]` target FPS (`60` -> 1, `30` -> 2, `20` -> 3, `15` -> 4; `<= 0` / absent -> 1).
    let raw = game_config
        .configuration
        .get(4)
        .copied()
        .map(|b| b as i8)
        .unwrap_or(0);
    if raw > 0 {
        (60 / i32::from(raw)).clamp(1, 4)
    } else {
        1
    }
}

fn sync_readonly_config_sys_vars(world: &mut WorldState, game_config: &GameConfig) {
    let cfg_event_dirs = i32::from(
        game_config
            .configuration
            .get(2)
            .copied()
            .filter(|&d| matches!(d, 4 | 8))
            .unwrap_or_else(|| game_config.direction_count().unwrap_or(4)),
    );
    let cfg_step_mode = i32::from(game_config.configuration.get(8).copied().unwrap_or(1));
    let cfg_choice_spacing = i32::from(game_config.configuration.get(12).copied().unwrap_or(9));
    let cfg_collision_layers = i32::from(game_config.configuration.get(36).copied().unwrap_or(0));
    world.systems.set_number(85, 0);
    world.systems.set_number(113, 0);
    world
        .systems
        .set_number(114, world.effective_behavior_version());
    world.systems.set_number(143, 0);
    world.systems.set_number(155, cfg_event_dirs);
    world.systems.set_number(156, cfg_step_mode);
    world
        .systems
        .set_number(157, world.default_char_spacing_squeeze);
    world.systems.set_number(158, world.default_line_spacing);
    world.systems.set_number(159, cfg_choice_spacing);
    world.systems.set_number(160, cfg_collision_layers);
}

fn decode_system_blend_mode(raw: i32) -> BlendMode {
    match raw {
        1 => BlendMode::Add,
        2 => BlendMode::Sub,
        3 => BlendMode::Multiply,
        _ => BlendMode::Normal,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn emit_choice_overlay(
    scene: &mut RenderScene,
    choice: &ChoiceState,
    revision: u64,
    viewport: [u32; 2],
    has_message: bool,
    msg_y: f32,
    sys_pos: [i32; 2],
    default_sys_pos: [i32; 2],
    default_choice_font: u32,
    ruby_font_size: u32,
    show_window_box: bool,
    skin: Option<(&str, [u32; 2])>,
    cursor_skin: Option<(&str, [u32; 2])>,
    palette: &[[u8; 3]],
    default_line_spacing: i32,
    spacing_scale: i32,
    reset_line_height_on_ay: bool,
    skip_leading_newline: bool,
    shadow_offset: i32,
    base_screen_scale: u32,
    choice_line_spacing: i32,
    choice_cursor_blend: BlendMode,
    char_spacing_squeeze: i32,
    snap_integer_coords: bool,
    metrics: &mut dyn TextMetricsProvider,
) -> Vec<[f32; 4]> {
    emit_choice_overlay_with_margins(
        scene,
        choice,
        revision,
        viewport,
        has_message,
        msg_y,
        sys_pos,
        default_sys_pos,
        default_choice_font,
        ruby_font_size,
        show_window_box,
        skin,
        cursor_skin,
        palette,
        default_line_spacing,
        spacing_scale,
        reset_line_height_on_ay,
        skip_leading_newline,
        shadow_offset,
        base_screen_scale,
        choice_line_spacing,
        choice_cursor_blend,
        char_spacing_squeeze,
        snap_integer_coords,
        0,
        [-999, -999],
        metrics,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_choice_overlay_with_margins(
    scene: &mut RenderScene,
    choice: &ChoiceState,
    revision: u64,
    viewport: [u32; 2],
    has_message: bool,
    msg_y: f32,
    sys_pos: [i32; 2],
    default_sys_pos: [i32; 2],
    default_choice_font: u32,
    ruby_font_size: u32,
    show_window_box: bool,
    skin: Option<(&str, [u32; 2])>,
    cursor_skin: Option<(&str, [u32; 2])>,
    palette: &[[u8; 3]],
    _default_line_spacing: i32,
    spacing_scale: i32,
    reset_line_height_on_ay: bool,
    skip_leading_newline: bool,
    shadow_offset: i32,
    base_screen_scale: u32,
    choice_line_spacing: i32,
    choice_cursor_blend: BlendMode,
    char_spacing_squeeze: i32,
    snap_integer_coords: bool,
    eff_ver: i32,
    sys_choice_margin: [i32; 2],
    metrics: &mut dyn TextMetricsProvider,
) -> Vec<[f32; 4]> {
    struct LaidOutChoice {
        plain_text: String,
        font_size: u32,
        logical_size: [u32; 2],
        canvas_size: [u32; 2],
        pad: [i32; 2],
        row_gap_after: f32,
        row_align: crate::rich_text::TextAlign,
        runs: Vec<crate::render_scene::DynamicTextRun>,
    }

    let [vw, vh] = viewport;
    let vw_f = vw as f32;
    let vh_f = vh as f32;
    let font_f = default_choice_font.max(6) as f32;
    let use_sys26_margins =
        eff_ver >= 230 && sys_choice_margin[0] > -900 && sys_choice_margin[1] > -900;

    let shadow = shadow_offset.clamp(-8, 8);
    let choice_layout_opts = LayoutOptions {
        default_font_size: default_choice_font,
        ruby_font_size,
        // Native WOLF initializes `op=102` line spacing from `Game.dat cfg[12]` (`選択肢の改行間隔`),
        // which inline `\space[N]` inside any option may override and carry to subsequent options.
        default_line_spacing: choice_line_spacing,
        spacing_scale,
        progressive: false,
        reset_line_height_on_ay,
        skip_leading_newline,
        cursor_scale: resolve_rich_text_cursor_scale(viewport, base_screen_scale),
        char_spacing_squeeze,
        snap_integer_coords,
    };
    // Native WOLF (`Game.exe` `sub_458E60` + `sub_4DB5B0` + `sub_48F900`): concatenates all
    // `102` options with `"\n"` into one rich-text pass, so `\f[N]`, `\E`, `\c[N]`, `\font[N]`,
    // and `\space[N]` set on an earlier option carry forward to subsequent options unless overridden.
    let mut carry = RichTextLayoutCarry::from_options(choice_layout_opts);
    let mut laid_out: Vec<LaidOutChoice> = Vec::with_capacity(choice.options.len());
    for raw_opt in &choice.options {
        let mut adapter = &mut *metrics;
        let layout_res = layout_rich_text_lenient_with_carry(
            raw_opt,
            choice_layout_opts,
            &mut carry,
            &mut adapter,
        );
        let fallback_font = carry.style.font_size.max(6);
        let row_gap_after = (carry.line_spacing * spacing_scale / 32) as f32;
        if let Ok(layout) = layout_res {
            let laid = layout_to_overlay_runs_padded(&layout, palette, 0, shadow);
            let (runs, plain_text, font_size) = merge_visible_overlay_runs_with_shadows(
                &laid.runs,
                &laid.run_shadows,
                None,
                fallback_font,
                shadow,
            );
            laid_out.push(LaidOutChoice {
                plain_text,
                font_size,
                logical_size: [layout.width.max(1), layout.height.max(1)],
                canvas_size: laid.canvas_size,
                pad: laid.pad,
                row_gap_after,
                row_align: carry.alignment,
                runs,
            });
        } else {
            let fallback_h = fallback_font + 6;
            let fallback_w = (raw_opt.chars().count().max(1) as u32 * fallback_font)
                .min(vw.saturating_sub(40).max(32));
            laid_out.push(LaidOutChoice {
                plain_text: raw_opt.clone(),
                font_size: fallback_font,
                logical_size: [fallback_w.max(1), fallback_h],
                canvas_size: [fallback_w.max(1), fallback_h],
                pad: [0, 0],
                row_gap_after,
                row_align: carry.alignment,
                runs: Vec::new(),
            });
        }
    }

    let count = laid_out.len().max(1);
    let mut row_heights = Vec::with_capacity(laid_out.len());
    let mut row_ys = Vec::with_capacity(laid_out.len());
    let mut cursor_row_y = 0.0_f32;
    let mut max_opt_w = 0.0_f32;
    for (idx, opt) in laid_out.iter().enumerate() {
        let rh = if use_sys26_margins {
            (opt.logical_size[1] as f32).max(6.0)
        } else {
            (opt.canvas_size[1] as f32).max(font_f)
        };
        row_ys.push(cursor_row_y);
        row_heights.push(rh);
        if idx + 1 < laid_out.len() {
            let gap = if use_sys26_margins {
                opt.row_gap_after
            } else {
                opt.row_gap_after.max((font_f * 0.2).clamp(2.0, 6.0))
            };
            cursor_row_y += (rh + gap).max(4.0);
        } else {
            cursor_row_y += rh;
        }
        let opt_w = if use_sys26_margins {
            opt.logical_size[0] as f32
        } else {
            opt.canvas_size[0] as f32
        };
        max_opt_w = max_opt_w.max(opt_w);
    }

    let max_box_w = (vw_f - 16.0).max(48.0);
    let (pad_x, pad_y, inner_extra_w, box_w, box_h) = if use_sys26_margins {
        // IDA `sub_962AB0` + `sub_963370`: on WOLF `>= 2.30`, `Sys[26]` (`X余白`) and `Sys[27]`
        // (`Y余白`) define the exact box padding around the concatenated choice text extent.
        let px = sys_choice_margin[0].max(0) as f32;
        let py = sys_choice_margin[1].max(0) as f32;
        let bw = (max_opt_w + px * 2.0).clamp(16.0, max_box_w);
        let bh = (cursor_row_y + py * 2.0).clamp(16.0, (vh_f - 8.0).max(24.0));
        (px, py, 0.0, bw, bh)
    } else {
        let px = (font_f * 0.55).clamp(5.0, 14.0);
        let py = (font_f * 0.4).clamp(4.0, 10.0);
        let (min_box_w, extra_w) = if show_window_box {
            (
                (font_f * 6.0).clamp(64.0, 220.0).min(max_box_w),
                (font_f * 0.5).clamp(4.0, 12.0),
            )
        } else {
            // When `Sys[14] == 0` hides the outer frame, wrap the choice cursor snugly around the
            // widest option instead of stretching short prompts (`Yes`/`No`) to a 64px bar.
            ((font_f * 2.0).clamp(24.0, 48.0).min(max_box_w), 0.0)
        };
        let bw = (max_opt_w + px * 2.0 + extra_w).clamp(min_box_w, max_box_w);
        let bh = (cursor_row_y + py * 2.0).min((vh_f - 16.0).max(24.0));
        (px, py, extra_w, bw, bh)
    };

    // Official WOLF `Sys[3]`/`Sys[4]` semantics (`fe2.exe` `0x4bae40..0x4baf12`):
    // - Values `< -1` (e.g. `-1000`) or `>= viewport` (e.g. `Sys[4] = 376` on `360p`) intentionally
    //   hide built-in `102` choices off-screen for custom picture menus (`Sys[20]`): cull cleanly.
    // - `Sys[3]` ALWAYS anchors horizontally at TOP-CENTER (`box_x = anchor_x - box_w * 0.5`),
    //   using `default_sys_pos[0]` when `Sys[3]` is `0` or `-1` (including when `Sys[3]` equals
    //   `default_sys_pos[0]`, e.g., `160` on `320x240`).
    // - `Sys[4]` anchors vertically at TOP (`box_y = sys4`) when customized (`!= 0, -1, default`),
    //   clamped inside the viewport so borders and bottom options never clip off-screen.
    let is_custom_x = sys_pos[0] != 0 && sys_pos[0] != -1 && sys_pos[0] != default_sys_pos[0];
    let is_custom_y = sys_pos[1] != 0 && sys_pos[1] != -1 && sys_pos[1] != default_sys_pos[1];
    let intentionally_offscreen = (is_custom_x && (sys_pos[0] < -1 || sys_pos[0] >= vw as i32))
        || (is_custom_y && (sys_pos[1] < -1 || sys_pos[1] >= vh as i32));
    if intentionally_offscreen {
        return Vec::new();
    }

    let anchor_x = if sys_pos[0] == 0 || sys_pos[0] == -1 {
        if default_sys_pos[0] > 0 && default_sys_pos[0] < vw as i32 {
            default_sys_pos[0]
        } else {
            (vw / 2) as i32
        }
    } else if sys_pos[0] == default_sys_pos[0] && sys_pos[0] >= vw as i32 {
        (vw / 2) as i32
    } else {
        sys_pos[0]
    };
    let has_custom_y = is_custom_y;
    let raw_box_x = anchor_x as f32 - box_w * 0.5;
    let raw_box_y = if has_custom_y {
        sys_pos[1] as f32
    } else if has_message {
        (msg_y - box_h - 8.0).max(8.0)
    } else {
        ((vh_f - box_h) * 0.5).max(8.0)
    };
    let box_x = raw_box_x.clamp(0.0, (vw_f - box_w).max(0.0));
    let box_y = raw_box_y.clamp(0.0, (vh_f - box_h).max(0.0));

    if show_window_box {
        emit_ui_window_box(
            &mut scene.quads,
            900_100,
            [box_x, box_y, box_w, box_h],
            skin,
        );
    }

    // Highlight active choice cursor bar: render `SysDB[10][2]` (`CursorBase.png`) as a native
    // 9-slice frame when available, falling back to the translucent highlight bar only if absent.
    let cursor_idx = choice.cursor.min(count.saturating_sub(1));
    let active_row_y = row_ys.get(cursor_idx).copied().unwrap_or(0.0);
    let active_row_h = row_heights.get(cursor_idx).copied().unwrap_or(font_f);
    let scale_f = base_screen_scale.max(1) as f32;
    let (cursor_rect, row_hit_x, row_hit_w, row_hit_pad_y) = if use_sys26_margins {
        // IDA `sub_963370` + `sub_963BA0`: cursor hugs text X by `min(Sys[26], 4) / scale` and
        // text Y by `3 / scale`.
        let cx_pad = (sys_choice_margin[0].clamp(0, 4) as f32) / scale_f;
        let cy_pad = 3.0 / scale_f;
        let text_left = box_x + pad_x;
        let cw = (max_opt_w + cx_pad * 2.0).max(8.0);
        let rect = [
            text_left - cx_pad,
            box_y + pad_y + active_row_y - cy_pad,
            cw,
            active_row_h + cy_pad * 2.0,
        ];
        (rect, text_left - cx_pad, cw, cy_pad)
    } else {
        let cursor_inset_x = if show_window_box {
            (pad_x * 0.5).clamp(3.0, 6.0)
        } else {
            0.0
        };
        let cw = (box_w - cursor_inset_x * 2.0).max(8.0);
        let rect = [
            box_x + cursor_inset_x,
            box_y + pad_y + active_row_y,
            cw,
            active_row_h,
        ];
        (rect, box_x + cursor_inset_x, cw, 0.0)
    };
    emit_ui_cursor_box(
        &mut scene.quads,
        900_109,
        cursor_rect,
        cursor_skin,
        choice_cursor_blend,
    );

    // DynamicText quad + structured rich-text descriptor for each option.
    let text_inset_x = if show_window_box {
        pad_x + (inner_extra_w * 0.35).floor()
    } else {
        pad_x
    };
    let inner_max_w = (box_w - text_inset_x * 2.0).max(8.0);
    let mut row_hit_rects = Vec::with_capacity(laid_out.len());
    for (i, opt) in laid_out.into_iter().enumerate() {
        let pic_id = CHOICE_OVERLAY_PICTURE_ID_BASE - i as i32;
        let row_y = box_y + pad_y + row_ys[i];
        let row_h = row_heights[i];
        row_hit_rects.push([
            row_hit_x,
            row_y - row_hit_pad_y,
            row_hit_w,
            row_h + row_hit_pad_y * 2.0,
        ]);
        let (opt_x, opt_y, opt_w, opt_h) = if use_sys26_margins {
            let cw = (opt.canvas_size[0] as f32).min(vw_f).max(1.0);
            let ch = (opt.canvas_size[1] as f32).min(vh_f).max(1.0);
            // Match native WOLF (`sub_458E60`), where all options share one concatenated layout
            // width `max_opt_w` so `<C>`/`<R>` align shorter options across the full choice box.
            let align_shift = ((max_opt_w - opt.logical_size[0] as f32).max(0.0)
                * f32::from(opt.row_align as u8)
                * 0.5)
                .floor();
            let ox = box_x + pad_x + align_shift - opt.pad[0] as f32;
            let oy = row_y - opt.pad[1] as f32;
            (ox, oy, cw, ch)
        } else {
            let ow = (opt.canvas_size[0] as f32).min(inner_max_w).max(1.0);
            let oh = (opt.canvas_size[1] as f32).min(row_h).max(1.0);
            let ox = if show_window_box {
                box_x + text_inset_x
            } else {
                box_x + ((box_w - ow) * 0.5).max(pad_x * 0.5)
            };
            let oy = row_y + (row_h - oh) * 0.5;
            (ox, oy, ow, oh)
        };
        let rect = snap_text_overlay_rect([opt_x, opt_y, opt_w, opt_h], snap_integer_coords);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(900_110 + i as i32),
            texture: TextureRef::DynamicText {
                picture_id: pic_id,
                revision,
            },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: rect[0],
                y: rect[1],
                width: rect[2],
                height: rect[3],
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        scene.text_overlays.push(DynamicTextOverlay {
            picture_id: pic_id,
            revision,
            text: opt.plain_text,
            rect,
            canvas_size: opt.canvas_size,
            font_size: opt.font_size,
            color: [255, 255, 255, 255],
            runs: opt.runs,
        });
    }
    row_hit_rects
}

fn emit_ui_cursor_box(
    quads: &mut Vec<DrawQuad>,
    layer_id: i32,
    rect: [f32; 4],
    cursor_skin: Option<(&str, [u32; 2])>,
    blend: BlendMode,
) {
    let [x, y, w, h] = rect;
    if let Some((path, skin_size)) = cursor_skin
        && let Ok(spec) = NineSliceSpec::new(path, skin_size, w as i32, h as i32)
    {
        let [cw_u, ch_u] = spec.corner_size();
        let cw = (cw_u as f32).min(w * 0.5);
        let ch = (ch_u as f32).min(h * 0.5);
        let mid_w = (w - cw * 2.0).max(0.0);
        let mid_h = (h - ch * 2.0).max(0.0);
        let xs = [x, x + cw, x + cw + mid_w];
        let ys = [y, y + ch, y + ch + mid_h];
        let ws = [cw, mid_w, cw];
        let hs = [ch, mid_h, ch];
        let u_steps = spec.u_steps();
        let v_steps = spec.v_steps();
        for row in 0..3 {
            for col in 0..3 {
                if ws[col] <= 0.0 || hs[row] <= 0.0 {
                    continue;
                }
                quads.push(DrawQuad {
                    layer: RenderLayer::UiPicture(layer_id),
                    texture: TextureRef::ImagePath(spec.skin_path.clone()),
                    uv: UvRect {
                        u_min: u_steps[col],
                        v_min: v_steps[row],
                        u_max: u_steps[col + 1],
                        v_max: v_steps[row + 1],
                    },
                    geometry: QuadGeometry::Rect {
                        x: xs[col],
                        y: ys[row],
                        width: ws[col],
                        height: hs[row],
                    },
                    rotation: 0.0,
                    opacity: 255,
                    rgb_tint: [0, 0, 0],
                    blend,
                    masked: false,
                });
            }
        }
        return;
    }

    quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(layer_id),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 165,
        rgb_tint: [-110, -70, 0],
        blend,
        masked: false,
    });
}

fn emit_ui_window_box(
    quads: &mut Vec<DrawQuad>,
    layer_base: i32,
    rect: [f32; 4],
    skin: Option<(&str, [u32; 2])>,
) {
    let [x, y, w, h] = rect;
    if let Some((path, skin_size)) = skin
        && let Ok(spec) = NineSliceSpec::new(path, skin_size, w as i32, h as i32)
    {
        let [cw_u, ch_u] = spec.corner_size();
        let cw = (cw_u as f32).min(w * 0.5);
        let ch = (ch_u as f32).min(h * 0.5);
        let mid_w = (w - cw * 2.0).max(0.0);
        let mid_h = (h - ch * 2.0).max(0.0);
        let xs = [x, x + cw, x + cw + mid_w];
        let ys = [y, y + ch, y + ch + mid_h];
        let ws = [cw, mid_w, cw];
        let hs = [ch, mid_h, ch];
        let u_steps = spec.u_steps();
        let v_steps = spec.v_steps();
        let mut seq = 0i32;
        for row in 0..3 {
            for col in 0..3 {
                if ws[col] <= 0.0 || hs[row] <= 0.0 {
                    continue;
                }
                quads.push(DrawQuad {
                    layer: RenderLayer::UiPicture(layer_base + seq),
                    texture: TextureRef::ImagePath(spec.skin_path.clone()),
                    uv: UvRect {
                        u_min: u_steps[col],
                        v_min: v_steps[row],
                        u_max: u_steps[col + 1],
                        v_max: v_steps[row + 1],
                    },
                    geometry: QuadGeometry::Rect {
                        x: xs[col],
                        y: ys[row],
                        width: ws[col],
                        height: hs[row],
                    },
                    rotation: 0.0,
                    opacity: 235,
                    rgb_tint: [0, 0, 0],
                    blend: BlendMode::Normal,
                    masked: false,
                });
                seq += 1;
            }
        }
        return;
    }

    // Fallback translucent dark-navy window box + crisp 2px border
    quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(layer_base),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 216,
        rgb_tint: [-225, -210, -175],
        blend: BlendMode::Normal,
        masked: false,
    });
    let b = 2.0_f32;
    let borders = [
        [x, y, w, b],
        [x, y + h - b, w, b],
        [x, y + b, b, (h - b * 2.0).max(0.0)],
        [x + w - b, y + b, b, (h - b * 2.0).max(0.0)],
    ];
    for (idx, br) in borders.into_iter().enumerate() {
        quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(layer_base + 1 + idx as i32),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: br[0],
                y: br[1],
                width: br[2],
                height: br[3],
            },
            rotation: 0.0,
            opacity: 235,
            rgb_tint: [-25, -20, -10],
            blend: BlendMode::Normal,
            masked: false,
        });
    }
}

/// Loads `BasicData/EncodedIconList.*` (`cappy_game.exe 0x47d721`, `misao_gamepro.exe 0x459170`),
/// mapping each icon's numeric ID (`atoi(name[4..])`) to its VFS path (`BasicData/{filename}`).
fn load_encoded_icon_table(assets: &mut dyn AssetHost) -> std::collections::BTreeMap<u32, String> {
    let mut table = std::collections::BTreeMap::new();
    let list_path = assets.list_paths().into_iter().find(|p| {
        let lower = p.replace('\\', "/").to_ascii_lowercase();
        lower.starts_with("basicdata/encodediconlist")
            || lower.starts_with("data/basicdata/encodediconlist")
    });
    let Some(list_path) = list_path else {
        return table;
    };
    let Ok(bytes) = assets.read_bytes(&list_path) else {
        return table;
    };
    let (text, _) = wolf_data::decode_text_document(&bytes, wolf_data::TextEncoding::Auto);
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().replace('\\', "/");
        if trimmed.is_empty() {
            continue;
        }
        let base = trimmed.rsplit('/').next().unwrap_or(&trimmed);
        if base.len() <= 4 {
            continue;
        }
        let digit_prefix: String = base[4..]
            .chars()
            .take(4)
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let Ok(icon_id) = digit_prefix.parse::<u32>() else {
            continue;
        };
        let path = if trimmed.contains('/') {
            trimmed
        } else {
            format!("BasicData/{trimmed}")
        };
        table.entry(icon_id).or_insert(path);
    }
    table
}

fn load_database_pair(
    assets: &mut dyn AssetHost,
    world: &mut WorldState,
    kind: DatabaseKind,
    dat_path: &str,
    project_path: &str,
    required: bool,
    parse_opts: &ParseOptions,
) -> Result<(), EngineError> {
    if !required && !assets.exists(dat_path) {
        return Ok(());
    }
    let raw_dat_bytes = assets.read_bytes(dat_path)?;
    let dat_bytes =
        unprotect_basic_data(&raw_dat_bytes, BasicDataKind::DataBase).map_err(|source| {
            EngineError::Vfs {
                path: dat_path.to_owned(),
                source,
            }
        })?;
    let parsed_db = parse_database(&dat_bytes, parse_opts).map_err(|source| EngineError::Data {
        path: dat_path.to_owned(),
        source,
    })?;
    let project = if assets.exists(project_path) {
        let raw_proj = assets.read_bytes(project_path)?;
        let proj_bytes = unprotect_database_project(&raw_proj);
        Some(
            parse_database_project(&proj_bytes, parsed_db.value.is_utf8, parse_opts).map_err(
                |source| EngineError::Data {
                    path: project_path.to_owned(),
                    source,
                },
            )?,
        )
    } else {
        None
    };
    world
        .databases
        .load(kind, &parsed_db.value, project.as_ref())?;
    Ok(())
}

fn resolve_map_path(world: &WorldState, map_id: u32) -> Result<String, EngineError> {
    let raw = world.databases.read_text(DatabaseAddress {
        kind: DatabaseKind::System,
        type_id: 0,
        row: map_id as usize,
        field: 0,
    })?;
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty()
        || normalized.starts_with('/')
        || normalized.contains(':')
        || normalized.contains('\0')
        || normalized.split('/').any(|p| p == "..")
    {
        return Err(EngineError::Boot(format!(
            "unsafe or empty map path for map {map_id}: {raw:?}"
        )));
    }
    Ok(normalized)
}

fn resolve_base_screen_scale(game_config: &GameConfig) -> u32 {
    game_config
        .configuration
        .get(32)
        .copied()
        .map(u32::from)
        .filter(|&s| (1..=3).contains(&s))
        .or_else(|| {
            game_config
                .configuration
                .get(21)
                .copied()
                .map(u32::from)
                .filter(|&s| (1..=3).contains(&s))
        })
        .unwrap_or(1)
}

fn apply_game_ini_audio_mask(world: &mut WorldState, se_and_bgm: i32) {
    // SEandBGM: 0=mute all, 1=SE only, 2=BGM/BGS only, 3=both
    let bgm = if (se_and_bgm & 2) != 0 { 100 } else { 0 };
    let se = if (se_and_bgm & 1) != 0 { 100 } else { 0 };
    world.systems.set_number(100, bgm);
    world.systems.set_number(101, bgm);
    world.systems.set_number(102, se);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::FixedTextMetrics;

    fn assert_all_within_viewport(scene: &RenderScene, viewport: [u32; 2]) {
        let vw = viewport[0] as f32;
        let vh = viewport[1] as f32;
        for q in &scene.quads {
            if let QuadGeometry::Rect {
                x,
                y,
                width,
                height,
            } = q.geometry
            {
                assert!(
                    x >= -0.01 && y >= -0.01 && x + width <= vw + 0.01 && y + height <= vh + 0.01,
                    "quad {:?} rect [{x}, {y}, {}x{}] exceeds viewport {viewport:?}",
                    q.layer,
                    width,
                    height
                );
            }
        }
        for ov in &scene.text_overlays {
            let [x, y, w, h] = ov.rect;
            assert!(
                x >= -0.01 && y >= -0.01 && x + w <= vw + 0.01 && y + h <= vh + 0.01,
                "overlay {} rect {:?} exceeds viewport {viewport:?}",
                ov.picture_id,
                ov.rect
            );
        }
    }

    #[test]
    fn choice_overlay_anchors_sys3_top_center_fits_compact_320x240_and_culls_offscreen() {
        let mut metrics = FixedTextMetrics::default();
        let make_choice = |opts: &[&str]| ChoiceState {
            options: opts.iter().map(|s| (*s).to_owned()).collect(),
            targets: vec![0; opts.len()],
            cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
            exit_pc: 0,
            cursor: 0,
            prev_up: false,
            prev_down: false,
            prev_confirm: false,
            prev_cancel: false,
            left_target: None,
            right_target: None,
            force_exit_target: None,
            prev_left: false,
            prev_right: false,
            attached_message: None,
        };

        // 1. Compact 320x240 at Sys[3]=200 (top-center), Sys[4]=160, font=10 (3 CJK options)
        let mut sc1 = RenderScene::new(320, 240);
        emit_choice_overlay(
            &mut sc1,
            &make_choice(&["开始", "继续", "离开"]),
            1,
            [320, 240],
            false,
            160.0,
            [200, 160],
            [160, 85],
            10,
            0,
            true,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            0,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        assert_all_within_viewport(&sc1, [320, 240]);
        let box_quad = sc1
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::UiPicture(900_100))
            .unwrap();
        if let QuadGeometry::Rect { x, y, width, .. } = box_quad.geometry {
            assert!(
                ((x + width * 0.5) - 200.0).abs() < 0.01,
                "Sys[3] must center box horizontally"
            );
            assert!((y - 160.0).abs() < 0.01, "Sys[4] must anchor box top");
        } else {
            panic!("expected rect");
        }
        assert_eq!(sc1.text_overlays.len(), 3);

        // 2. Compact 320x240 at Sys[3]=250, Sys[4]=175, font=12 (3 katakana/kanji options)
        let mut sc2 = RenderScene::new(320, 240);
        emit_choice_overlay(
            &mut sc2,
            &make_choice(&["　スタート", "コンティニュー", "  ゲーム終了"]),
            1,
            [320, 240],
            false,
            160.0,
            [250, 175],
            [160, 85],
            12,
            0,
            true,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            0,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        assert_all_within_viewport(&sc2, [320, 240]);
        assert_eq!(sc2.text_overlays.len(), 3);

        // 3. Sentinel `-1` and explicit `Sys[3] == default_sys3 == 160` BOTH center horizontally at `160`!
        let mut sc_def = RenderScene::new(320, 240);
        emit_choice_overlay(
            &mut sc_def,
            &make_choice(&["Yes", "No"]),
            1,
            [320, 240],
            false,
            160.0,
            [-1, -1],
            [160, 85],
            12,
            0,
            true,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            0,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        assert_all_within_viewport(&sc_def, [320, 240]);
        assert_eq!(sc_def.text_overlays.len(), 2);
        if let QuadGeometry::Rect { x, width, .. } = sc_def
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::UiPicture(900_100))
            .unwrap()
            .geometry
        {
            assert!(((x + width * 0.5) - 160.0).abs() < 0.01);
        }

        // 3b. `Sys[3] == 160 == default_sys3` + `show_window_box == false` (`Sys[14] == 0`):
        // centers horizontally at `x = 160`, omits `900_100..=900_104` window frame, keeps cursor & text!
        let mut sc_fe2 = RenderScene::new(320, 240);
        emit_choice_overlay(
            &mut sc_fe2,
            &make_choice(&["はじめから", "つづきから"]),
            1,
            [320, 240],
            false,
            160.0,
            [160, 130],
            [160, 85],
            12,
            0,
            false,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            1,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        assert_all_within_viewport(&sc_fe2, [320, 240]);
        assert!(
            sc_fe2
                .quads
                .iter()
                .all(|q| !matches!(q.layer, RenderLayer::UiPicture(900_100..=900_108))),
            "Sys[14] == 0 must omit built-in 102 window box quads"
        );
        let cursor_quad = sc_fe2
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::UiPicture(900_109))
            .unwrap();
        if let QuadGeometry::Rect { x, width, .. } = cursor_quad.geometry {
            assert!(
                ((x + width * 0.5) - 160.0).abs() < 0.01,
                "Sys[3]=160 == default_sys3 must still center horizontally at 160"
            );
        } else {
            panic!("expected rect");
        }
        assert_eq!(sc_fe2.text_overlays.len(), 2);

        // 4. Off-screen hiding sentinels (`-1000, -1000` and `Sys[4] >= vh`) cull cleanly to 0 quads!
        for off in [[-1000, -1000], [310, 376]] {
            let mut sc_off = RenderScene::new(640, 360);
            emit_choice_overlay(
                &mut sc_off,
                &make_choice(&["A", "B"]),
                1,
                [640, 360],
                false,
                240.0,
                off,
                [320, 170],
                16,
                0,
                true,
                None,
                None,
                &[],
                0,
                32,
                true,
                false,
                0,
                1,
                9,
                BlendMode::Normal,
                0,
                false,
                &mut metrics,
            );
            assert!(sc_off.quads.is_empty());
            assert!(sc_off.text_overlays.is_empty());
        }

        // 5. Native `Sys[21]` drop shadow & `default_outline_width = 0` (`Circle` vs `Fire Embrace II`):
        // - `shadow == 0` (`Circle`): single foreground run with `outline_width == 0` (no 360° halo).
        assert_eq!(sc_def.text_overlays[0].runs.len(), 1);
        assert!(matches!(
            sc_def.text_overlays[0].runs[0].kind,
            crate::render_scene::DynamicTextRunKind::Text {
                outline_width: 0,
                ..
            }
        ));
        // - `shadow == 1` (`Fire Embrace II`): pure-black shadow run at `(+1, +1)` BEFORE foreground.
        let mut sc_shadow = RenderScene::new(320, 240);
        emit_choice_overlay(
            &mut sc_shadow,
            &make_choice(&["Yes"]),
            1,
            [320, 240],
            false,
            160.0,
            [-1, -1],
            [160, 85],
            12,
            0,
            true,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            1,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        let ov_sh = &sc_shadow.text_overlays[0];
        assert_eq!(ov_sh.runs.len(), 2);
        assert!(matches!(
            ov_sh.runs[0].kind,
            crate::render_scene::DynamicTextRunKind::Text {
                color_rgb: [0, 0, 0],
                outline_width: 0,
                ..
            }
        ));
        assert!(matches!(
            ov_sh.runs[1].kind,
            crate::render_scene::DynamicTextRunKind::Text {
                color_rgb: [255, 255, 255],
                outline_width: 0,
                ..
            }
        ));
        assert_eq!(ov_sh.runs[0].x, ov_sh.runs[1].x);
        assert_eq!(ov_sh.runs[0].y, ov_sh.runs[1].y);
        assert_eq!(ov_sh.runs[0].backbuffer_offset, [1, 1]);
        assert_eq!(ov_sh.runs[1].backbuffer_offset, [0, 0]);

        // 6. `#652` Misao HD (`640x360`, `base_screen_scale = 2`): choice layout uses `cursor_scale = 2`
        // so consecutive odd `\my[-9]` shifts accumulate in sub-units without per-tag truncation loss.
        let mut sc_hd = RenderScene::new(640, 360);
        emit_choice_overlay(
            &mut sc_hd,
            &make_choice(&[r"A\my[-9]\my[-9]B"]),
            1,
            [640, 360],
            false,
            240.0,
            [-1, -1],
            [320, 170],
            15,
            0,
            true,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            0,
            2,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        let ov_hd = &sc_hd.text_overlays[0];
        assert_eq!(ov_hd.runs.len(), 2);
        assert_eq!(
            ov_hd.runs[1].y - ov_hd.runs[0].y,
            -9,
            "base_screen_scale=2 on 640x360 must divide combined -18 by 2 -> -9px"
        );
    }

    #[test]
    fn wave13_choice_cursor_blend_sys22_cfg12_spacing_and_snap_coords() {
        assert_eq!(decode_system_blend_mode(0), BlendMode::Normal);
        assert_eq!(decode_system_blend_mode(1), BlendMode::Add);
        assert_eq!(decode_system_blend_mode(2), BlendMode::Sub);
        assert_eq!(decode_system_blend_mode(3), BlendMode::Multiply);
        assert_eq!(decode_system_blend_mode(99), BlendMode::Normal);

        let mut metrics = FixedTextMetrics::default();
        let choice = ChoiceState {
            options: vec!["First".into(), "Second".into()],
            targets: vec![0, 0],
            cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
            exit_pc: 0,
            cursor: 0,
            prev_up: false,
            prev_down: false,
            prev_confirm: false,
            prev_cancel: false,
            left_target: None,
            right_target: None,
            force_exit_target: None,
            prev_left: false,
            prev_right: false,
            attached_message: None,
        };

        // 1. Default cfg[12]=9 + Sys[22]=1 (Add)
        let mut sc_compact = RenderScene::new(640, 480);
        emit_choice_overlay(
            &mut sc_compact,
            &choice,
            1,
            [640, 480],
            false,
            320.0,
            [-1, -1],
            [320, 170],
            14,
            0,
            true,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            0,
            1,
            9,
            decode_system_blend_mode(1),
            0,
            false,
            &mut metrics,
        );
        let cursor_add = sc_compact
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::UiPicture(900_109))
            .unwrap();
        assert_eq!(cursor_add.blend, BlendMode::Add);
        let pitch_compact =
            sc_compact.text_overlays[1].rect[1] - sc_compact.text_overlays[0].rect[1];

        // 2. Wider cfg[12]=24 + Sys[22]=3 (Multiply) + cfg[14] integer coordinate snap
        let mut sc_wide = RenderScene::new(640, 480);
        emit_choice_overlay(
            &mut sc_wide,
            &choice,
            1,
            [640, 480],
            false,
            320.0,
            [-1, -1],
            [320, 170],
            14,
            0,
            true,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            0,
            1,
            24,
            decode_system_blend_mode(3),
            0,
            true,
            &mut metrics,
        );
        let cursor_mul = sc_wide
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::UiPicture(900_109))
            .unwrap();
        assert_eq!(cursor_mul.blend, BlendMode::Multiply);
        let pitch_wide = sc_wide.text_overlays[1].rect[1] - sc_wide.text_overlays[0].rect[1];
        assert!(
            pitch_wide > pitch_compact,
            "cfg[12]=24 pitch ({pitch_wide}) must exceed cfg[12]=9 pitch ({pitch_compact})"
        );
        for ov in &sc_wide.text_overlays {
            assert_eq!(ov.rect[0].fract(), 0.0, "cfg[14]>=1 must snap X to integer");
            assert_eq!(ov.rect[1].fract(), 0.0, "cfg[14]>=1 must snap Y to integer");
        }
    }

    #[test]
    fn wave13_boot_defaults_cfg_getters_and_font_slot_5_syss67() {
        use crate::host::InMemorySaveStore;
        use std::collections::BTreeMap;

        struct MiniAssets(BTreeMap<String, Vec<u8>>);
        impl AssetHost for MiniAssets {
            fn exists(&self, path: &str) -> bool {
                self.0.contains_key(path)
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                self.0
                    .get(path)
                    .cloned()
                    .ok_or_else(|| HostError::NotFound(path.to_owned()))
            }
            fn image_dimensions(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
                Ok([256, 256])
            }
        }

        let push_u32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        let push_i32 = |out: &mut Vec<u8>, v: i32| out.extend_from_slice(&v.to_le_bytes());
        let push_bytes = |out: &mut Vec<u8>, b: &[u8]| {
            push_u32(out, b.len() as u32);
            out.extend_from_slice(b);
        };
        let push_str = |out: &mut Vec<u8>, s: &str| {
            let mut raw = s.as_bytes().to_vec();
            raw.push(0);
            push_bytes(out, &raw);
        };

        // Build minimal Game.dat with explicit Wave 13 cfg bytes
        let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
        let mut cfg = vec![0u8; 40];
        cfg[0] = 32; // tile_size
        cfg[1] = 4; // player dirs
        cfg[2] = 8; // event dirs
        cfg[5] = 1; // shadows enabled
        cfg[7] = 3; // patterns
        cfg[8] = 1; // full-tile steps
        cfg[10] = (-2_i8) as u8; // char_spacing_squeeze = -2
        cfg[11] = 4; // message line spacing = 4
        cfg[12] = 18; // choice line spacing = 18
        cfg[14] = 1; // snap_integer_coords = true
        cfg[17] = 5; // EN language ID -> `124 0x3000 sel 24` == 2 (IDA `0x9FDBB9`; cfg[20] & Sys[141] unmapped in 3.72)
        cfg[18] = 1; // smooth scaling default -> Sys[140] = 1
        cfg[36] = 2; // collision layer limit = 2
        push_bytes(&mut game_dat, &cfg);
        push_u32(&mut game_dat, 8);
        push_str(&mut game_dat, "Wave13Title");
        push_str(&mut game_dat, "0000-0000");
        push_bytes(&mut game_dat, b"KEY");
        for _ in 0..4 {
            push_str(&mut game_dat, "");
        }
        push_str(&mut game_dat, "CharaChip/hero.png");
        let size_pos = game_dat.len();
        push_u32(&mut game_dat, 0);
        push_u32(&mut game_dat, 0);
        let word_count = 24usize;
        push_u32(&mut game_dat, word_count as u32);
        let mut words = vec![0i16; word_count];
        words[16] = 640;
        words[17] = 480;
        words[18] = 369;
        for w in words {
            game_dat.extend_from_slice(&w.to_le_bytes());
        }
        push_u32(&mut game_dat, 0);
        push_u32(&mut game_dat, 0);
        let declared = (game_dat.len() - 1) as u32;
        game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

        // Minimal empty database (valid UTF-8 v0xC3)
        let mut empty_db = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
        ];
        push_u32(&mut empty_db, 1);
        empty_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut empty_db, 0);
        push_u32(&mut empty_db, 1);
        push_u32(&mut empty_db, 1000);
        push_u32(&mut empty_db, 0);
        empty_db.push(0xC3);

        // Minimal valid TileSetData.dat (32-slot UTF-8 v0xD3)
        let mut ts_dat = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
        ];
        push_u32(&mut ts_dat, 1);
        push_str(&mut ts_dat, "MainSet");
        push_str(&mut ts_dat, "MapChip/base.png");
        for _ in 1..32 {
            push_str(&mut ts_dat, "");
        }
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        ts_dat.extend(std::iter::repeat_n(0u8, 32));
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        for _ in 0..32 {
            push_i32(&mut ts_dat, 0);
        }
        ts_dat.push(0xD3);

        let mut map = BTreeMap::new();
        map.insert("BasicData/Game.dat".into(), game_dat);
        map.insert("BasicData/SysDatabase.dat".into(), empty_db.clone());
        map.insert("BasicData/DataBase.dat".into(), empty_db.clone());
        map.insert("BasicData/CDataBase.dat".into(), empty_db);
        map.insert("BasicData/TileSetData.dat".into(), ts_dat);

        let mut assets = MiniAssets(map);
        let mut saves = InMemorySaveStore::default();
        let mut engine =
            WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

        // Boot system variable defaults
        assert_eq!(engine.world.systems.number(7), 0);
        assert_eq!(engine.world.systems.number(17), -1);
        assert_eq!(engine.world.systems.number(18), -1);
        assert_eq!(engine.world.systems.number(19), -1);
        assert_eq!(engine.world.systems.number(22), 0);
        assert_eq!(engine.world.systems.number(37), 1);
        for slot in 87..=91 {
            assert_eq!(engine.world.systems.number(slot), -1);
        }
        assert_eq!(engine.world.systems.number(85), 0);
        assert_eq!(engine.world.systems.number(113), 0);
        assert_eq!(engine.world.systems.number(114), 369);
        assert_eq!(engine.world.systems.number(125), 5);
        assert_eq!(engine.world.systems.number(131), 0);
        assert_eq!(engine.world.systems.number(132), 0);
        assert_eq!(engine.world.systems.number(134), 1);
        assert_eq!(engine.world.systems.number(135), 1);
        assert_eq!(engine.world.systems.number(136), 1000);
        assert_eq!(engine.world.systems.number(140), 1);
        assert_eq!(engine.world.systems.number(143), 0);
        assert_eq!(engine.world.systems.number(150), 0);
        assert_eq!(engine.world.systems.number(163), 1);
        assert_eq!(engine.world.game_language_id, 2);
        // Read-only Game.dat config getters Sys[155..=160]
        assert_eq!(engine.world.systems.number(155), 8);
        assert_eq!(engine.world.systems.number(156), 1);
        assert_eq!(engine.world.systems.number(157), -2);
        assert_eq!(engine.world.systems.number(158), 4);
        assert_eq!(engine.world.systems.number(159), 18);
        assert_eq!(engine.world.systems.number(160), 2);
        // cfg[10] & cfg[14] runtime wiring
        assert_eq!(engine.world.default_char_spacing_squeeze, -2);
        assert!(engine.pictures.snap_text_coords());

        // SysS[70] gamepad type boot default & live `input.pad_connected` sync (`GamePro.exe` `0x9d7933`)
        assert_eq!(engine.world.systems.string(70), "");
        let mut connected_in = InputState {
            pad_connected: true,
            ..InputState::default()
        };
        engine
            .step_tick(&connected_in, &mut assets, &mut saves)
            .unwrap();
        assert_eq!(engine.world.systems.string(70), "XBOX_360");
        connected_in.pad_connected = false;
        engine
            .step_tick(&connected_in, &mut assets, &mut saves)
            .unwrap();
        assert_eq!(engine.world.systems.string(70), "");

        // SysS[67] 5th font slot override (while keeping 4-slot `font_slot_overrides()` compat)
        engine.world.systems.set_string(62, "FontA".into()).unwrap();
        engine
            .world
            .systems
            .set_string(67, "FontFifth".into())
            .unwrap();
        assert_eq!(
            engine.font_slot_overrides(),
            [Some("FontA"), None, None, None]
        );
        assert_eq!(
            engine.font_slot_overrides_all(),
            [Some("FontA"), None, None, None, Some("FontFifth")]
        );
    }

    #[test]
    fn wave13c_wolf220_cfg35_absent_spacing_scale_and_choice_cursor_9slice_snug_width() {
        use crate::host::InMemorySaveStore;
        use std::collections::BTreeMap;

        // 1. WOLF 2.20 (`cfg.len() == 22 < 36`, `tile_size = 16`, `cfg[11] = 6` like `The Boogie Man`):
        //    absent `cfg[35]` must set `world.spacing_scale == 16` (NOT 32!).
        struct MiniAssets(BTreeMap<String, Vec<u8>>);
        impl AssetHost for MiniAssets {
            fn exists(&self, path: &str) -> bool {
                self.0.contains_key(path)
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                self.0
                    .get(path)
                    .cloned()
                    .ok_or_else(|| HostError::NotFound(path.to_owned()))
            }
            fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
                if path.eq_ignore_ascii_case("SystemFile/CursorBase.png") {
                    Ok([18, 18])
                } else {
                    Ok([256, 256])
                }
            }
        }

        let push_u32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        let push_i32 = |out: &mut Vec<u8>, v: i32| out.extend_from_slice(&v.to_le_bytes());
        let push_bytes = |out: &mut Vec<u8>, b: &[u8]| {
            push_u32(out, b.len() as u32);
            out.extend_from_slice(b);
        };
        let push_str = |out: &mut Vec<u8>, s: &str| {
            let mut raw = s.as_bytes().to_vec();
            raw.push(0);
            push_bytes(out, &raw);
        };

        let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
        let mut cfg = vec![0u8; 22]; // cfg.len() == 22 < 36 (no cfg[35]!)
        cfg[0] = 16; // 16px tiles (320x240 WOLF 2.20)
        cfg[1] = 4;
        cfg[7] = 3;
        cfg[8] = 1;
        cfg[11] = 6; // default_line_spacing = 6
        push_bytes(&mut game_dat, &cfg);
        push_u32(&mut game_dat, 8);
        push_str(&mut game_dat, "BoogieStyle220");
        push_str(&mut game_dat, "0000-0000");
        push_bytes(&mut game_dat, b"KEY");
        for _ in 0..4 {
            push_str(&mut game_dat, "");
        }
        push_str(&mut game_dat, "CharaChip/hero.png");
        let size_pos = game_dat.len();
        push_u32(&mut game_dat, 0);
        push_u32(&mut game_dat, 0);
        let word_count = 24usize;
        push_u32(&mut game_dat, word_count as u32);
        let mut words = vec![0i16; word_count];
        words[16] = 320;
        words[17] = 240;
        words[18] = 220;
        for w in words {
            game_dat.extend_from_slice(&w.to_le_bytes());
        }
        push_u32(&mut game_dat, 0);
        push_u32(&mut game_dat, 0);
        let declared = (game_dat.len() - 1) as u32;
        game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

        // SysDB with types 0..=10 where SysDB[10][2] field 0 = "SystemFile/CursorBase.png"
        let mut sys_db = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
        ];
        push_u32(&mut sys_db, 11);
        for t in 0..11 {
            sys_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
            push_u32(&mut sys_db, 0);
            if t == 10 {
                push_u32(&mut sys_db, 1);
                push_u32(&mut sys_db, 2000);
                push_u32(&mut sys_db, 3);
                push_str(&mut sys_db, "");
                push_str(&mut sys_db, "SystemFile/WindowBase.png");
                push_str(&mut sys_db, "SystemFile/CursorBase.png");
            } else {
                push_u32(&mut sys_db, 1);
                push_u32(&mut sys_db, 1000);
                push_u32(&mut sys_db, 0);
            }
        }
        sys_db.push(0xC3);

        let mut empty_db = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
        ];
        push_u32(&mut empty_db, 1);
        empty_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut empty_db, 0);
        push_u32(&mut empty_db, 1);
        push_u32(&mut empty_db, 1000);
        push_u32(&mut empty_db, 0);
        empty_db.push(0xC3);

        let mut ts_dat = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
        ];
        push_u32(&mut ts_dat, 1);
        push_str(&mut ts_dat, "MainSet");
        push_str(&mut ts_dat, "MapChip/base.png");
        for _ in 1..32 {
            push_str(&mut ts_dat, "");
        }
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        ts_dat.extend(std::iter::repeat_n(0u8, 32));
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        for _ in 0..32 {
            push_i32(&mut ts_dat, 0);
        }
        ts_dat.push(0xD3);

        let mut files = BTreeMap::new();
        files.insert("BasicData/Game.dat".into(), game_dat);
        files.insert("BasicData/SysDatabase.dat".into(), sys_db);
        files.insert("BasicData/DataBase.dat".into(), empty_db.clone());
        files.insert("BasicData/CDataBase.dat".into(), empty_db);
        files.insert("BasicData/TileSetData.dat".into(), ts_dat);

        let mut assets = MiniAssets(files);
        let mut saves = InMemorySaveStore::default();
        let engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
        assert_eq!(engine.world.default_line_spacing, 6);
        assert_eq!(
            engine.world.spacing_scale, 16,
            "WOLF 2.20 absent cfg[35] with 16px tiles must default spacing_scale to 16"
        );
        assert_eq!(
            engine.resolve_cursor_skin(&mut assets),
            Some(("SystemFile/CursorBase.png".into(), [18, 18]))
        );

        // 2. Choice cursor renders 9-slice `SysDB[10][2]` quads + snug width when `!show_window_box`
        let mut metrics = FixedTextMetrics::default();
        let choice = ChoiceState {
            options: vec!["Yes".into(), "No".into()],
            targets: vec![0, 0],
            cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
            exit_pc: 0,
            cursor: 0,
            prev_up: false,
            prev_down: false,
            prev_confirm: false,
            prev_cancel: false,
            left_target: None,
            right_target: None,
            force_exit_target: None,
            prev_left: false,
            prev_right: false,
            attached_message: None,
        };
        let mut sc_skin = RenderScene::new(320, 240);
        emit_choice_overlay(
            &mut sc_skin,
            &choice,
            1,
            [320, 240],
            false,
            160.0,
            [160, 120],
            [160, 85],
            12,
            0,
            false,
            None,
            Some(("SystemFile/CursorBase.png", [18, 18])),
            &[],
            6,
            16,
            true,
            false,
            0,
            1,
            9,
            BlendMode::Add,
            0,
            false,
            &mut metrics,
        );
        let cursor_quads: Vec<_> = sc_skin
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::UiPicture(900_109))
            .collect();
        assert_eq!(
            cursor_quads.len(),
            9,
            "9-slice cursor skin must emit 9 quads on layer 900_109"
        );
        assert!(cursor_quads.iter().all(|q| {
            q.texture == TextureRef::ImagePath("SystemFile/CursorBase.png".into())
                && q.blend == BlendMode::Add
        }));
        let min_x = cursor_quads
            .iter()
            .map(|q| match q.geometry {
                QuadGeometry::Rect { x, .. } => x,
                _ => panic!("expected rect"),
            })
            .fold(f32::INFINITY, f32::min);
        let max_x = cursor_quads
            .iter()
            .map(|q| match q.geometry {
                QuadGeometry::Rect { x, width, .. } => x + width,
                _ => panic!("expected rect"),
            })
            .fold(f32::NEG_INFINITY, f32::max);
        let cursor_w = max_x - min_x;
        assert!(
            cursor_w < 50.0,
            "snug !show_window_box Yes/No cursor width ({cursor_w}) must be < 50px (not forced to 64px)"
        );
        assert!(
            ((min_x + max_x) * 0.5 - 160.0).abs() < 0.01,
            "snug cursor must stay centered on anchor_x=160"
        );
        // Option text sits centered horizontally inside the snug cursor box
        let yes_rect = sc_skin.text_overlays[0].rect;
        assert!(
            ((yes_rect[0] + yes_rect[2] * 0.5) - 160.0).abs() < 0.01,
            "Yes text center must align with anchor_x=160"
        );

        // 3. Fallback to single SolidWhite quad when `cursor_skin` is None
        let mut sc_fallback = RenderScene::new(320, 240);
        emit_choice_overlay(
            &mut sc_fallback,
            &choice,
            1,
            [320, 240],
            false,
            160.0,
            [160, 120],
            [160, 85],
            12,
            0,
            false,
            None,
            None,
            &[],
            6,
            16,
            true,
            false,
            0,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        let fb_quads: Vec<_> = sc_fallback
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::UiPicture(900_109))
            .collect();
        assert_eq!(fb_quads.len(), 1);
        assert_eq!(fb_quads[0].texture, TextureRef::SolidWhite);
    }

    #[test]
    fn boot_honors_base_screen_scale_for_hd_backing_render_scale() {
        use crate::host::InMemorySaveStore;
        use std::collections::BTreeMap;

        struct MiniAssets(BTreeMap<String, Vec<u8>>);
        impl AssetHost for MiniAssets {
            fn exists(&self, path: &str) -> bool {
                self.0.contains_key(path)
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                self.0
                    .get(path)
                    .cloned()
                    .ok_or_else(|| HostError::NotFound(path.to_owned()))
            }
            fn image_dimensions(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
                Ok([256, 256])
            }
        }

        let push_u32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        let push_i32 = |out: &mut Vec<u8>, v: i32| out.extend_from_slice(&v.to_le_bytes());
        let push_bytes = |out: &mut Vec<u8>, b: &[u8]| {
            push_u32(out, b.len() as u32);
            out.extend_from_slice(b);
        };
        let push_str = |out: &mut Vec<u8>, s: &str| {
            let mut raw = s.as_bytes().to_vec();
            raw.push(0);
            push_bytes(out, &raw);
        };

        let make_game_dat = |w: i16, h: i16, base_scale: u8| -> Vec<u8> {
            let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
            let mut cfg = vec![0u8; 36];
            cfg[0] = 32;
            cfg[1] = 8;
            cfg[4] = 60;
            cfg[32] = base_scale;
            push_bytes(&mut game_dat, &cfg);
            push_u32(&mut game_dat, 8);
            push_str(&mut game_dat, "HdScaleTest");
            push_str(&mut game_dat, "0000-0000");
            push_bytes(&mut game_dat, b"KEY");
            for _ in 0..4 {
                push_str(&mut game_dat, "");
            }
            push_str(&mut game_dat, "CharaChip/hero.png");
            let size_pos = game_dat.len();
            push_u32(&mut game_dat, 0);
            push_u32(&mut game_dat, 0);
            let word_count = 24usize;
            push_u32(&mut game_dat, word_count as u32);
            let mut words = vec![0i16; word_count];
            words[16] = w;
            words[17] = h;
            words[18] = 350;
            for word in words {
                game_dat.extend_from_slice(&word.to_le_bytes());
            }
            push_u32(&mut game_dat, 0);
            push_u32(&mut game_dat, 0);
            let declared = (game_dat.len() - 1) as u32;
            game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
            game_dat
        };

        let mut empty_db = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
        ];
        push_u32(&mut empty_db, 1);
        empty_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut empty_db, 0);
        push_u32(&mut empty_db, 1);
        push_u32(&mut empty_db, 1000);
        push_u32(&mut empty_db, 0);
        empty_db.push(0xC3);

        let mut ts_dat = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
        ];
        push_u32(&mut ts_dat, 1);
        push_str(&mut ts_dat, "MainSet");
        push_str(&mut ts_dat, "MapChip/base.png");
        for _ in 1..32 {
            push_str(&mut ts_dat, "");
        }
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        ts_dat.extend(std::iter::repeat_n(0u8, 32));
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        for _ in 0..32 {
            push_i32(&mut ts_dat, 0);
        }
        ts_dat.push(0xD3);

        let mut base_files = BTreeMap::new();
        base_files.insert("BasicData/SysDatabase.dat".into(), empty_db.clone());
        base_files.insert("BasicData/DataBase.dat".into(), empty_db.clone());
        base_files.insert("BasicData/CDataBase.dat".into(), empty_db);
        base_files.insert("BasicData/TileSetData.dat".into(), ts_dat);

        // 1. 640x360 with WOLF 3.x cfg[32]=2 -> render_scale=2 (1280x720 HiDPI backing)
        let mut hd_files = base_files.clone();
        hd_files.insert("BasicData/Game.dat".into(), make_game_dat(640, 360, 2));
        let mut assets = MiniAssets(hd_files);
        let mut saves = InMemorySaveStore::default();
        let engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
        assert_eq!(engine.viewport, [640, 360]);
        assert_eq!(engine.render_scale, 2);
        assert_eq!(engine.backing_dimensions(), [1280, 720]);

        // 2. 1280x720 with cfg[32]=2 would exceed 1920x1080 -> capped to render_scale=1
        let mut capped_files = base_files;
        capped_files.insert("BasicData/Game.dat".into(), make_game_dat(1280, 720, 2));
        let mut assets_capped = MiniAssets(capped_files);
        let mut saves_capped = InMemorySaveStore::default();
        let engine_capped = WolfEngine::boot(
            &mut assets_capped,
            &mut saves_capped,
            EngineConfig::default(),
        )
        .unwrap();
        assert_eq!(engine_capped.viewport, [1280, 720]);
        assert_eq!(engine_capped.render_scale, 1);
        assert_eq!(engine_capped.backing_dimensions(), [1280, 720]);
    }

    #[test]
    fn choice_overlay_carries_rich_text_font_size_and_outline_across_options() {
        // Issue #15 (`Drago Noka` 1.59 Simplified Chinese): option 0 specifies `\E\f[50]` while
        // option 1 (`设置`) omits it. Native WOLF concatenates all `102` options with `"\n"` in
        // one rich-text pass (`Game.exe` `sub_458E60`), so `\f[50]` and `\E` carry forward.
        let choice = ChoiceState {
            options: vec!["\\E\\f[50]新游戏".into(), "设置".into()],
            targets: vec![0, 1],
            cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
            exit_pc: 0,
            cursor: 0,
            prev_up: false,
            prev_down: false,
            prev_confirm: false,
            prev_cancel: false,
            left_target: None,
            right_target: None,
            force_exit_target: None,
            prev_left: false,
            prev_right: false,
            attached_message: None,
        };
        let mut scene = RenderScene::new(1280, 720);
        let mut metrics = FixedTextMetrics::default();
        emit_choice_overlay(
            &mut scene,
            &choice,
            1,
            [1280, 720],
            false,
            0.0,
            [890, 424],
            [640, 360],
            28,
            0,
            false,
            None,
            None,
            &[[255, 255, 255]],
            0,
            32,
            true,
            false,
            0,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            &mut metrics,
        );
        assert_eq!(scene.text_overlays.len(), 2);
        let opt0 = &scene.text_overlays[0];
        let opt1 = &scene.text_overlays[1];
        assert_eq!(opt0.text, "新游戏");
        assert_eq!(opt1.text, "设置");
        assert_eq!(opt0.font_size, 50);
        assert_eq!(
            opt1.font_size, 50,
            "second choice option must inherit \\f[50] from first option"
        );
        assert!(
            opt0.runs.iter().any(|r| matches!(
                r.kind,
                crate::render_scene::DynamicTextRunKind::Text { outline_width, .. } if outline_width >= 1
            )),
            "first option must enable \\E outline"
        );
        assert!(
            opt1.runs.iter().any(|r| matches!(
                r.kind,
                crate::render_scene::DynamicTextRunKind::Text { outline_width, .. } if outline_width >= 1
            )),
            "second option must inherit \\E outline"
        );
        assert_eq!(
            opt0.canvas_size[1], opt1.canvas_size[1],
            "both choice rows must have matching text canvas height"
        );
    }

    #[test]
    fn phase2_engine_writable_sys28_sys71_72_cfg4_frame_step_render_flags_timings_and_sys127_reload()
     {
        use crate::host::InMemorySaveStore;
        use std::collections::BTreeMap;

        struct MiniAssets(BTreeMap<String, Vec<u8>>);
        impl AssetHost for MiniAssets {
            fn exists(&self, path: &str) -> bool {
                self.0.contains_key(path)
            }
            fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
                self.0
                    .get(path)
                    .cloned()
                    .ok_or_else(|| HostError::NotFound(path.to_owned()))
            }
            fn image_dimensions(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
                Ok([256, 256])
            }
        }

        let push_u32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        let push_i32 = |out: &mut Vec<u8>, v: i32| out.extend_from_slice(&v.to_le_bytes());
        let push_bytes = |out: &mut Vec<u8>, b: &[u8]| {
            push_u32(out, b.len() as u32);
            out.extend_from_slice(b);
        };
        let push_str = |out: &mut Vec<u8>, s: &str| {
            let mut raw = s.as_bytes().to_vec();
            raw.push(0);
            push_bytes(out, &raw);
        };

        // Game.dat with cfg[4]=30 (30 FPS -> frame_step=2), cfg[17]=5 (EN -> 2), cfg[18]=1 (smooth),
        // cfg[34]=1 (cyclic walk), cfg[37]=1 (250 coercion), cfg[38]=1 (PMA), cfg[40]=1 (numpad diag).
        let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
        let mut cfg = vec![0u8; 43];
        cfg[0] = 32;
        cfg[1] = 4;
        cfg[2] = 4;
        cfg[4] = 30;
        cfg[7] = 3;
        cfg[8] = 1;
        cfg[17] = 5;
        cfg[18] = 1;
        cfg[34] = 1;
        cfg[37] = 1;
        cfg[38] = 1;
        cfg[40] = 1;
        push_bytes(&mut game_dat, &cfg);
        push_u32(&mut game_dat, 8);
        push_str(&mut game_dat, "Phase2Title");
        push_str(&mut game_dat, "0000-0000");
        push_bytes(&mut game_dat, b"KEY");
        for _ in 0..4 {
            push_str(&mut game_dat, "");
        }
        push_str(&mut game_dat, "CharaChip/hero.png");
        let size_pos = game_dat.len();
        push_u32(&mut game_dat, 0);
        push_u32(&mut game_dat, 0);
        let word_count = 24usize;
        push_u32(&mut game_dat, word_count as u32);
        let mut words = vec![0i16; word_count];
        words[16] = 640;
        words[17] = 480;
        words[18] = 372;
        for w in words {
            game_dat.extend_from_slice(&w.to_le_bytes());
        }
        push_u32(&mut game_dat, 0);
        push_u32(&mut game_dat, 0);
        let declared = (game_dat.len() - 1) as u32;
        game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

        let mut empty_db = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
        ];
        push_u32(&mut empty_db, 1);
        empty_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut empty_db, 0);
        push_u32(&mut empty_db, 1);
        push_u32(&mut empty_db, 1000);
        push_u32(&mut empty_db, 0);
        empty_db.push(0xC3);

        let mut ts_dat = vec![
            0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
        ];
        push_u32(&mut ts_dat, 1);
        push_str(&mut ts_dat, "MainSet");
        push_str(&mut ts_dat, "MapChip/base.png");
        for _ in 1..32 {
            push_str(&mut ts_dat, "");
        }
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        ts_dat.extend(std::iter::repeat_n(0u8, 32));
        ts_dat.push(0xFF);
        push_u32(&mut ts_dat, 32);
        for _ in 0..32 {
            push_i32(&mut ts_dat, 0);
        }
        ts_dat.push(0xD3);

        let mut files = BTreeMap::new();
        files.insert("BasicData/Game.dat".into(), game_dat);
        files.insert("BasicData/SysDatabase.dat".into(), empty_db.clone());
        files.insert("BasicData/DataBase.dat".into(), empty_db.clone());
        files.insert("BasicData/CDataBase.dat".into(), empty_db);
        files.insert("BasicData/TileSetData.dat".into(), ts_dat);

        let mut assets = MiniAssets(files);
        let mut saves = InMemorySaveStore::default();
        let mut engine =
            WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

        // Check cfg[4]=30, cfg[17]=5, cfg[18]=1, cfg[37]=1, cfg[40]=1 boot setup
        assert_eq!(engine.frame_step, 2);
        assert_eq!(engine.target_fps(), 30);
        assert_eq!(engine.vm.frame_step, 2);
        assert_eq!(engine.world.systems.number(31), 30);
        assert_eq!(engine.world.systems.number(32), 30);
        assert_eq!(engine.world.game_language_id, 2);
        assert!(engine.world.db_250_type_coercion);
        assert!(engine.world.numpad_diagonal_enabled);
        assert_eq!(engine.world.systems.number(140), 1);

        // Writable Sys[28] increments in place `(cur + 1) % 10_000_000`
        engine.world.write_system_number(28, 9_999_999).unwrap();
        let out1 = engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .unwrap();
        assert_eq!(engine.world.systems.number(28), 0);
        engine.world.write_system_number(28, 500).unwrap();
        engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .unwrap();
        assert_eq!(engine.world.systems.number(28), 501);

        // RenderScene flags wired from Sys[122], Sys[125], Sys[140], cfg[38]
        assert_eq!(out1.render_scene.font_weight, 5);
        assert!(out1.render_scene.smooth_scaling);
        assert!(!out1.render_scene.map_smooth_zoom);
        assert!(out1.render_scene.premultiplied_alpha);

        engine.world.write_system_number(122, 1).unwrap();
        engine.world.write_system_number(125, 8).unwrap();
        engine.world.write_system_number(140, 0).unwrap();
        // Writable Sys[71/72] preserved across unchanged host pointer ticks, cleared on move
        engine.world.write_system_number(71, 210).unwrap();
        engine.world.write_system_number(72, 145).unwrap();
        let out2 = engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .unwrap();
        assert_eq!(out2.render_scene.font_weight, 8);
        assert!(!out2.render_scene.smooth_scaling);
        assert!(out2.render_scene.map_smooth_zoom);
        assert_eq!(engine.world.systems.number(71), 210);
        assert_eq!(engine.world.systems.number(72), 145);

        let mut moved = InputState::default();
        moved.pointer.position = [44.0, 55.0];
        engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
        assert_eq!(engine.world.systems.number(71), 44);
        assert_eq!(engine.world.systems.number(72), 55);
        assert_eq!(engine.world.script_mouse_override, None);

        // set_prev_frame_timings_us wired into 124 0x3000 sel 34/35 and frame_step=2 advances 180 wait by 2
        engine.set_prev_frame_timings_us(2450, 1890);
        let prog = ProgramId::Named("timings_wait".into());
        let mk_cmd = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
            span: wolf_data::Span::new(0, 0),
            opcode,
            args,
            indent: 0,
            strings: vec![],
            terminator: 0,
            movement: None,
            extension: None,
        };
        engine.library.register_program(
            prog.clone(),
            "timings_wait",
            vec![
                mk_cmd(124, vec![2_000_001, 0x3000, 34]),
                mk_cmd(124, vec![2_000_002, 0x3000, 35]),
                mk_cmd(180, vec![4]), // 4 frames @ frame_step=2 completes in 2 ticks!
                mk_cmd(121, vec![2_000_003, 99, 0, 0x04 | 0x08]),
            ],
        );
        engine
            .vm
            .spawn(
                crate::vm::FiberKind::Main,
                prog,
                crate::world::VarContext::default(),
                &engine.library,
            )
            .unwrap();
        // Tick 1: reads sel 34/35 and enters 4-frame wait
        engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
        assert_eq!(engine.world.globals.number(1), 24);
        assert_eq!(engine.world.globals.number(2), 18);
        assert_eq!(engine.world.globals.number(3), 0);
        // Tick 2: wait decrements 4 -> 2
        engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
        assert_eq!(engine.world.globals.number(3), 0);
        // Tick 3: wait decrements 2 -> 0 -> Ready -> V[3] = 99!
        engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
        assert_eq!(engine.world.globals.number(3), 99);

        // Sys[127] = 1 strips scene.tiles from create_snapshot()
        let ws = |s: &str| wolf_data::WolfString {
            text: s.into(),
            raw: s.as_bytes().to_vec(),
            encoding: wolf_data::TextEncoding::Utf8,
            span: wolf_data::Span::new(0, 0),
        };
        let test_map = wolf_data::Map {
            version: 103,
            is_utf8: true,
            compressed: false,
            had_guidelines_notice: false,
            unknown_byte_24: 0x66,
            label: ws("M"),
            tileset: 0,
            width: 2,
            height: 2,
            unknown: None,
            layers: 1,
            tiles_span: wolf_data::Span::new(0, 0),
            tiles: Some(vec![1, 2, 3, 4]),
            events: vec![],
        };
        let ts = engine.tilesets.tilesets[0].clone();
        engine.scene = Some(
            MapScene::load(
                0,
                &test_map,
                ts,
                Some(&engine.game_config),
                [0, 0],
                &engine.world,
            )
            .unwrap(),
        );
        engine.world.write_system_number(127, 1).unwrap();
        let snap = engine.create_snapshot();
        assert_eq!(snap.scene.as_ref().unwrap().tiles, None);
    }

    #[test]
    fn cmp3x_commit5a_choice_space_sys26_margins_and_center_align() {
        let mut scene = RenderScene::new(1280, 720);
        let choice = ChoiceState {
            options: vec!["<C>\\space[40]通常".into(), "スキップ".into()],
            targets: vec![0, 0],
            cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
            exit_pc: 0,
            cursor: 0,
            prev_up: false,
            prev_down: false,
            prev_confirm: false,
            prev_cancel: false,
            left_target: None,
            right_target: None,
            force_exit_target: None,
            prev_left: false,
            prev_right: false,
            attached_message: None,
        };
        let mut metrics = FixedTextMetrics::default();
        let rects = emit_choice_overlay_with_margins(
            &mut scene,
            &choice,
            1,
            [1280, 720],
            false,
            500.0,
            [640, 300],
            [640, 170],
            28,
            0,
            false,
            None,
            None,
            &[],
            0,
            32,
            true,
            false,
            0,
            1,
            9,
            BlendMode::Normal,
            0,
            false,
            350,
            [24, 24],
            &mut metrics,
        );
        assert_eq!(rects.len(), 2);
        // Row 1 must be spaced downward by row 0 height (28) + `\space[40]` = 68px!
        let dy = rects[1][1] - rects[0][1];
        assert!(
            (dy - 68.0).abs() < 1.0,
            "expected \\space[40] pitch ~68px, got {dy}"
        );
        // Shorter `<C>` option 0 ("通常") must center horizontally relative to wider option 1 ("スキップ").
        let o0 = &scene.text_overlays[0].rect;
        let o1 = &scene.text_overlays[1].rect;
        assert!(
            o0[0] > o1[0],
            "centered shorter option ({}) must start to the right of wider option ({})",
            o0[0],
            o1[0]
        );
    }
}
