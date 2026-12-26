//! [`WolfEngine`] cold boot, title-screen reset, database/tileset/icon loading, and `Game.dat`
//! configuration initialization helpers.

use super::{EngineConfig, EngineError, WolfEngine};
use crate::arithmetic::DatabaseKind;
use crate::audio::AudioController;
use crate::host::{AssetHost, SaveStore};
use crate::picture::PictureManager;
use crate::render_scene::RenderScene;
use crate::rich_text::resolve_rich_text_cursor_scale;
use crate::save::SaveReadCache;
use crate::scene::resolve_initial_position;
use crate::stuck::StuckDetector;
use crate::vm::{ProgramLibrary, Vm, VmConfig};
use crate::world::WorldState;
use wolf_data::{
    CommonEvents, GameConfig, GameIni, ParseOptions, TextEncoding, TileSetData,
    detect_dominant_cjk_hint, harmonize_legacy_cjk_with_hint, parse_common_events, parse_database,
    parse_database_project, parse_game, parse_game_ini, parse_tilesets,
};
use wolf_vfs::{BasicDataKind, unprotect_basic_data, unprotect_database_project};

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
        let mut parse_opts = ParseOptions::with_encoding(config.text_encoding);

        // 1. Parse BasicData/Game.dat (or pre-2.0 root `Game.dat` fallback, #26).
        let mut game_config = load_game_config(assets, &parse_opts)?;
        let viewport = game_config
            .logical_resolution()
            .map_or(config.fallback_viewport, |(w, h)| [w, h]);
        let base_screen_scale = resolve_base_screen_scale(&game_config);
        let native_draw_scale =
            resolve_rich_text_cursor_scale(viewport, base_screen_scale).max(1) as u32;
        let render_scale =
            resolve_boot_render_scale(viewport, native_draw_scale, config.render_scale);

        // 2. Parse optional Game.ini & CommonEvent.dat first so non-UTF-8 WOLF 2.x projects
        //    establish a consistent project-wide legacy CJK hint (`Gbk` vs `Big5`) before
        //    databases, `.project` schemas, tilesets, and single-string maps are parsed.
        let game_ini = load_optional_game_ini(assets, &parse_opts)?;
        let mut common_events = load_optional_common_events(assets, &parse_opts)?;
        if !game_config.is_utf8 && parse_opts.encoding == TextEncoding::Auto {
            let hint = detect_project_cjk_hint(&game_config, common_events.as_ref());
            if hint.is_some() {
                parse_opts = parse_opts.with_cjk_hint(hint);
                harmonize_game_config_with_hint(&mut game_config, hint);
                if let Some(ref mut ce) = common_events {
                    harmonize_common_events_with_hint(ce, hint);
                }
            }
        }
        let game_identity = game_config.title.as_str().to_owned();

        // 3. Initialize WorldState and load Databases (+ optional .project companions)
        let frame_step = resolve_frame_step(&game_config);
        let mut world = init_boot_world_state(
            &game_config,
            &game_ini,
            &game_identity,
            viewport,
            native_draw_scale,
            frame_step,
            &parse_opts,
            &config,
        )?;
        load_boot_databases(assets, &mut world, &parse_opts)?;
        world.databases.freeze_boot_static_baseline();
        let boot_static_databases = world.databases.boot_static_baseline();
        world.icon_table = load_encoded_icon_table(assets);

        // 4. Register parsed CommonEvent.dat into WorldState and ProgramLibrary
        let mut library = ProgramLibrary::new();
        if let Some(ref ce_data) = common_events {
            register_boot_common_events(ce_data, &mut world, &mut library);
        }

        // 5. Parse TileSetData.dat
        let tilesets = load_tilesets(assets, &parse_opts)?;

        // 6. Initialize VM, PictureManager, AudioController
        let mut vm = Vm::new(VmConfig {
            execution_mode: config.execution_mode,
            instruction_budget_per_tick: config.instruction_budget_per_tick,
            test_play: config.test_play,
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
            parse_opts,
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
            pending_triggered_events: std::collections::VecDeque::new(),
            pro_freeze_remaining_ticks: 0,
            seen_diagnostics: std::collections::HashSet::new(),
        };

        // 7. Resolve initial startup map + start coordinates from SysDB type 7 & load map
        if let Ok((map_id, start_tile)) = resolve_initial_position(&engine.world) {
            engine.load_map(map_id, [start_tile[0] * 2, start_tile[1] * 2], None, assets)?;
        }

        Ok(engine)
    }

    /// Reboots the engine back to the initial title state (`op=174` ReturnToTitle), preserving
    /// `self.config` and `self.render_scale` while cleanly resetting world state, VM fibers,
    /// map scene, pictures, audio controller, save-read cache, and `tick_count`.
    pub fn reset_to_title(
        &mut self,
        assets: &mut dyn AssetHost,
        saves: &mut dyn SaveStore,
    ) -> Result<(), EngineError> {
        let prev_text_hook = self.world.text_hook.clone();
        let mut boot_cfg = self.config.clone();
        boot_cfg.render_scale = Some(self.render_scale);
        let mut fresh = Self::boot(assets, saves, boot_cfg)?;
        fresh.config.render_scale = self.config.render_scale;
        fresh.world.text_hook = prev_text_hook;
        // Sys[120] (`ﾘｾｯﾄ履歴`): `0` fresh boot, `2` returned via `[タイトル画面へ]` (`op=174`).
        fresh.world.systems.set_number(120, 2);
        *self = fresh;
        Ok(())
    }
}

fn load_game_config(
    assets: &mut dyn AssetHost,
    parse_opts: &ParseOptions,
) -> Result<GameConfig, EngineError> {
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
    match parse_game(&game_bytes, parse_opts) {
        Ok(cfg) => Ok(cfg),
        Err(_) if game_dat_path == "Game.dat" => Err(EngineError::UnsupportedLegacyFormat(
            "WOLF RPG Editor alpha/pre-2.0 layout detected (unparseable root Game.dat without BasicData/Game.dat)".into(),
        )),
        Err(source) => Err(EngineError::Data {
            path: game_dat_path.into(),
            source,
        }),
    }
}

fn resolve_boot_render_scale(
    viewport: [u32; 2],
    native_draw_scale: u32,
    configured: Option<u32>,
) -> u32 {
    // Honor `resolve_rich_text_cursor_scale(viewport, base_screen_scale)` as the default HiDPI
    // backing scale whenever the resulting backing framebuffer fits within 1080p.
    let default_render_scale = RenderScene::recommended_render_scale(viewport).max(
        if viewport[0].saturating_mul(native_draw_scale) <= 1920
            && viewport[1].saturating_mul(native_draw_scale) <= 1080
        {
            native_draw_scale
        } else {
            1
        },
    );
    configured.unwrap_or(default_render_scale).clamp(1, 4)
}

fn load_optional_game_ini(
    assets: &mut dyn AssetHost,
    parse_opts: &ParseOptions,
) -> Result<GameIni, EngineError> {
    if assets.exists("Game.ini") {
        let ini_bytes = assets.read_bytes("Game.ini")?;
        parse_game_ini(&ini_bytes, parse_opts).map_err(|source| EngineError::Data {
            path: "Game.ini".into(),
            source,
        })
    } else {
        Ok(GameIni::default())
    }
}

pub(super) fn init_boot_world_state(
    game_config: &GameConfig,
    game_ini: &GameIni,
    game_identity: &str,
    viewport: [u32; 2],
    native_draw_scale: u32,
    frame_step: i32,
    parse_opts: &ParseOptions,
    config: &EngineConfig,
) -> Result<WorldState, EngineError> {
    let mut world = WorldState::new();
    world.execution_mode = config.execution_mode;
    world.rng.set_state(config.initial_rng_seed.max(1));
    world.systems.set_string(60, game_identity.to_owned())?;
    world.systems.set_string(79, game_identity.to_owned())?;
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
    // SysS[70] (`[読]ゲームパッドデバイス名`) and SysS[71] (`[読]ゲームパッドの種別`):
    // initialized empty at boot and synced live from `input.pad_connected`.
    world.systems.set_string(70, String::new())?;
    world.systems.set_string(71, String::new())?;

    apply_game_config_world_flags(&mut world, game_config);
    world.text_encoding = resolve_effective_text_encoding(game_config, parse_opts);
    world.ascii_ui_labels = world.game_language_id != 1
        || matches!(
            parse_opts.cjk_hint,
            Some(TextEncoding::Gbk | TextEncoding::Big5)
        )
        || matches!(parse_opts.encoding, TextEncoding::Gbk | TextEncoding::Big5);
    apply_boot_system_defaults(
        &mut world,
        game_config,
        game_ini,
        viewport,
        native_draw_scale,
        frame_step,
        BootSysInitMode::ColdBoot,
    );
    world.sync_deterministic_clock(0);
    sync_readonly_config_sys_vars(&mut world, game_config);
    Ok(world)
}

/// Controls whether [`apply_boot_system_defaults`] overwrites pre-populated defaults or only
/// backfills keys absent from a restored save snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BootSysInitMode {
    ColdBoot,
    RestoreBackfill,
}

/// Resolves the project-wide effective text encoding from `Game.dat` + `ParseOptions`.
pub(super) const fn resolve_effective_text_encoding(
    game_config: &GameConfig,
    parse_opts: &ParseOptions,
) -> TextEncoding {
    if game_config.is_utf8 {
        TextEncoding::Utf8
    } else if !matches!(parse_opts.encoding, TextEncoding::Auto) {
        parse_opts.encoding
    } else if let Some(hint @ (TextEncoding::Gbk | TextEncoding::Big5)) = parse_opts.cjk_hint {
        hint
    } else {
        TextEncoding::Auto
    }
}

/// Applies static `Game.dat` configuration flags onto `world` (used both on cold boot and after
/// restoring a save snapshot so upgraded runtime fields stay aligned with `BasicData/Game.dat`).
pub(super) fn apply_game_config_world_flags(world: &mut WorldState, game_config: &GameConfig) {
    world.behavior_version = game_config.behavior_version_word();
    world.game_language_id = resolve_game_language_id(game_config);
    world.is_utf8 = game_config.is_utf8;
    world.db_250_type_coercion = game_config
        .configuration
        .get(37)
        .copied()
        .is_some_and(|b| (b as i8) >= 1);
    world.numpad_diagonal_enabled = game_config.configuration.get(40).copied().unwrap_or(0) == 1;
    if let Some(&squeeze_byte) = game_config.configuration.get(10) {
        world.default_char_spacing_squeeze = i32::from(squeeze_byte as i8);
    }
    if let Some(&spacing_byte) = game_config.configuration.get(11) {
        world.default_line_spacing = i32::from(spacing_byte as i8);
    }
    world.spacing_scale = resolve_spacing_scale(game_config);
    world.modern_ui_layout = game_config.configuration.get(35).copied() == Some(1);
}

/// Populates native WOLF boot defaults for `Sys[N]` and `SysS[1..=6]`.
///
/// On [`BootSysInitMode::ColdBoot`], every default overrides `WorldState::new()` placeholders (such
/// as `Game.dat cfg[18]` -> `Sys[140]` and `Game.ini SEandBGM` -> `Sys[100..=102]`).
/// On [`BootSysInitMode::RestoreBackfill`], because [`crate::world::Slots::set_number`] always
/// retains explicit `0` entries in the backing `BTreeMap`, `entry(slot).or_insert(val)` backfills
/// newly introduced system variables (e.g. `Sys[134]`/`Sys[135]` gamepad direction enables,
/// `Sys[14]`, `Sys[74]`, `Sys[125]`) omitted by older snapshots without ever overwriting an
/// explicit `0` written by the game.
pub(super) fn apply_boot_system_defaults(
    world: &mut WorldState,
    game_config: &GameConfig,
    game_ini: &GameIni,
    viewport: [u32; 2],
    native_draw_scale: u32,
    frame_step: i32,
    mode: BootSysInitMode,
) {
    let overwrite = mode == BootSysInitMode::ColdBoot;
    let write_num = |world: &mut WorldState, slot: i32, val: i32| {
        if overwrite {
            world.systems.set_number(slot, val);
        } else {
            world.systems.numbers.entry(slot).or_insert(val);
        }
    };

    // Sys[8] (`9_000_008`): native WOLF default message/choice font size on boot.
    let default_sys8 = if viewport[0] >= 800 {
        28
    } else if viewport[0] >= 640 {
        22
    } else {
        12
    };
    let screen_size_class = crate::world::wolf_screen_size_class(viewport);
    let target_fps = (60 / frame_step).clamp(15, 60);
    let smooth_default = i32::from(game_config.configuration.get(18).copied().unwrap_or(0) != 0);
    // SEandBGM: 0=mute all, 1=SE only, 2=BGM/BGS only, 3=both.
    let bgm_default = if (game_ini.se_and_bgm & 2) != 0 {
        100
    } else {
        0
    };
    let se_default = if (game_ini.se_and_bgm & 1) != 0 {
        100
    } else {
        0
    };

    // Official WOLF key/gamepad display labels (SysS[1..=6], IDA `sub_9A57D0` / `0x7c23d8`).
    for (slot, label) in [
        (1i32, "Z"),
        (2, "X"),
        (3, "C"),
        (
            4,
            crate::world::wolf_pad_button_label_localized(301, world.ascii_ui_labels),
        ),
        (
            5,
            crate::world::wolf_pad_button_label_localized(302, world.ascii_ui_labels),
        ),
        (
            6,
            crate::world::wolf_pad_button_label_localized(303, world.ascii_ui_labels),
        ),
    ] {
        if overwrite {
            world.systems.strings.insert(slot, label.to_owned());
        } else {
            world
                .systems
                .strings
                .entry(slot)
                .or_insert_with(|| label.to_owned());
        }
    }

    // IDA-verified platform system variable defaults (`GamePro.exe` `0x959f14..0x959f3e`).
    for (slot, val) in [
        (7, 0),
        (8, default_sys8),
        (9, 120),
        (10, 1),
        (11, 1_000_000),
        (14, 1),
        (15, 25),
        (16, 15),
        (17, -1),
        (18, -1),
        (19, -1),
        (20, -1),
        (22, 0),
        (25, -1),
        (31, target_fps),
        (32, target_fps),
        (37, 1),
        (42, 1),
        (52, 144),
        (53, 145),
        (54, 146),
        (55, 301),
        (56, 302),
        (57, 303),
        (61, -1),
        (62, 0),
        (63, 0),
        (64, 0),
        (65, 255),
        (66, -1),
        (67, 0),
        (68, 0),
        (74, 1),
        (84, screen_size_class),
        (85, 0),
        (100, bgm_default),
        (101, bgm_default),
        (102, se_default),
        (111, 1),
        (113, 0),
        (114, world.effective_behavior_version()),
        (115, resolve_native_engine_version(game_config)),
        (116, viewport[0] as i32),
        (117, viewport[1] as i32),
        (118, i32::from(game_config.tile_size().unwrap_or(32))),
        (119, native_draw_scale as i32),
        (120, 0),
        (125, 5),
        (129, 100),
        (130, 100),
        (131, 0),
        (132, 0),
        (134, 1),
        (135, 1),
        (136, 0),
        (140, smooth_default),
        (141, i32::from(world.game_language_id == 2)),
        (143, 0),
        (146, 1),
        (150, 0),
        (163, 1),
    ] {
        write_num(world, slot, val);
    }
    for slot in 87..=91 {
        write_num(world, slot, -1);
    }
    // Native WOLF boot defaults for `Sys[1..=6]` (message/choice/pause cursor coords) and
    // `Sys[26]`/`Sys[27]` (choice window X/Y margins on `eff_ver >= 230`, IDA `sub_949380`).
    for idx in 1..=6 {
        if overwrite || !world.systems.numbers.contains_key(&idx) {
            let coord = world.default_ui_coord(idx);
            world.systems.set_number(idx, coord);
        }
    }
    let default_choice_margin = world.default_choice_margin(native_draw_scale);
    write_num(world, 26, default_choice_margin);
    write_num(world, 27, default_choice_margin);
    let kb_x = world.default_keyboard_input_coord(0);
    let kb_y = world.default_keyboard_input_coord(1);
    write_num(world, 40, kb_x);
    write_num(world, 41, kb_y);
}

fn load_boot_databases(
    assets: &mut dyn AssetHost,
    world: &mut WorldState,
    parse_opts: &ParseOptions,
) -> Result<(), EngineError> {
    load_database_pair(
        assets,
        world,
        DatabaseKind::System,
        "BasicData/SysDatabase.dat",
        "BasicData/SysDatabase.project",
        true,
        parse_opts,
    )?;
    load_database_pair(
        assets,
        world,
        DatabaseKind::User,
        "BasicData/DataBase.dat",
        "BasicData/DataBase.project",
        false,
        parse_opts,
    )?;
    load_database_pair(
        assets,
        world,
        DatabaseKind::Mutable,
        "BasicData/CDataBase.dat",
        "BasicData/CDataBase.project",
        false,
        parse_opts,
    )?;
    Ok(())
}

fn load_optional_common_events(
    assets: &mut dyn AssetHost,
    parse_opts: &ParseOptions,
) -> Result<Option<CommonEvents>, EngineError> {
    if !assets.exists("BasicData/CommonEvent.dat") {
        return Ok(None);
    }
    let raw_ce_bytes = assets.read_bytes("BasicData/CommonEvent.dat")?;
    let ce_bytes =
        unprotect_basic_data(&raw_ce_bytes, BasicDataKind::CommonEvent).map_err(|source| {
            EngineError::Vfs {
                path: "BasicData/CommonEvent.dat".into(),
                source,
            }
        })?;
    let parsed_ce =
        parse_common_events(&ce_bytes, parse_opts).map_err(|source| EngineError::Data {
            path: "BasicData/CommonEvent.dat".into(),
            source,
        })?;
    Ok(Some(parsed_ce.value))
}

fn register_boot_common_events(
    ce_data: &CommonEvents,
    world: &mut WorldState,
    library: &mut ProgramLibrary,
) {
    for ce in &ce_data.events {
        world
            .common_event_names
            .insert(ce.id, ce.name.as_str().to_owned());
    }
    library.register_common_events(ce_data);
}

pub(super) fn detect_project_cjk_hint(
    game_config: &GameConfig,
    common_events: Option<&CommonEvents>,
) -> Option<TextEncoding> {
    let mut refs = Vec::new();
    refs.push(&game_config.title);
    refs.push(&game_config.font);
    refs.extend(game_config.fallback_fonts.iter());
    refs.extend(game_config.extra_strings.iter());
    if let Some(ce_data) = common_events {
        for ev in &ce_data.events {
            refs.push(&ev.name);
            for cmd in &ev.commands {
                refs.extend(cmd.strings.iter());
            }
        }
    }
    let game_header_zh = [game_config.title.encoding, game_config.font.encoding]
        .into_iter()
        .find(|enc| matches!(enc, TextEncoding::Gbk | TextEncoding::Big5));
    match detect_dominant_cjk_hint(refs) {
        Some(TextEncoding::Cp932) if game_header_zh.is_some() => game_header_zh,
        other => other,
    }
}

fn harmonize_game_config_with_hint(game_config: &mut GameConfig, hint: Option<TextEncoding>) {
    let mut all_strings = Vec::new();
    all_strings.push(&mut game_config.title);
    all_strings.push(&mut game_config.font);
    all_strings.extend(game_config.fallback_fonts.iter_mut());
    all_strings.push(&mut game_config.default_character_graphic);
    all_strings.extend(game_config.extra_strings.iter_mut());
    harmonize_legacy_cjk_with_hint(all_strings, hint);
}

fn harmonize_common_events_with_hint(ce_data: &mut CommonEvents, hint: Option<TextEncoding>) {
    let mut all_strings = Vec::new();
    for ev in &mut ce_data.events {
        all_strings.push(&mut ev.name);
        all_strings.push(&mut ev.metadata.description);
        for cmd in &mut ev.commands {
            all_strings.extend(cmd.strings.iter_mut());
        }
        if let Some(ref mut tail) = ev.metadata.tail {
            all_strings.push(&mut tail.label);
        }
    }
    harmonize_legacy_cjk_with_hint(all_strings, hint);
}

fn load_tilesets(
    assets: &mut dyn AssetHost,
    parse_opts: &ParseOptions,
) -> Result<TileSetData, EngineError> {
    let raw_ts_bytes = assets.read_bytes("BasicData/TileSetData.dat")?;
    let ts_bytes =
        unprotect_basic_data(&raw_ts_bytes, BasicDataKind::TileSetData).map_err(|source| {
            EngineError::Vfs {
                path: "BasicData/TileSetData.dat".into(),
                source,
            }
        })?;
    parse_tilesets(&ts_bytes, parse_opts).map_err(|source| EngineError::Data {
        path: "BasicData/TileSetData.dat".into(),
        source,
    })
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
    let (text, _) = wolf_data::decode_text_document(&bytes, TextEncoding::Auto);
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
            .take_while(char::is_ascii_digit)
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

pub(super) fn resolve_frame_step(game_config: &GameConfig) -> i32 {
    // `Game.dat cfg[4]` target FPS (`60` -> 1, `30` -> 2, `20` -> 3, `15` -> 4; `<= 0` / absent -> 1).
    let raw = game_config
        .configuration
        .get(4)
        .copied()
        .map_or(0, |b| b as i8);
    if raw > 0 {
        (60 / i32::from(raw)).clamp(1, 4)
    } else {
        1
    }
}

pub(super) fn sync_readonly_config_sys_vars(world: &mut WorldState, game_config: &GameConfig) {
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
    // SysS[52] (`9_900_052`, `[読]起動データフォルダ`, `GamePro.exe` `0x4011b0` / `0x9f76b7`):
    // startup data folder name, initialized to `"Data/"` on native `Game.exe` / `GamePro.exe`.
    let _ = world.systems.set_string(52, "Data/".to_owned());
    // SysS[73] (`9_900_073`, `[読]Basicﾃﾞｰﾀﾌｫﾙﾀﾞ`): initialized to `"BasicData"`.
    let _ = world.systems.set_string(73, "BasicData".to_owned());
    // SysS[76] (`9_900_076`, `[読]OSの言語名`): initialized to `"Japanese"` matching Browser Woditor.
    let _ = world.systems.set_string(76, "Japanese".to_owned());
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

pub(super) fn resolve_native_engine_version(game_config: &GameConfig) -> i32 {
    if let Some(ver) = game_config.native_version_word()
        && ver > 0
    {
        return i32::from(ver);
    }
    if game_config.is_utf8 {
        // WOLF 3.x `Game.dat` frequently stores `word[18] == 0` while native `GamePro.exe` still
        // exposes a positive `3xx` version in `Sys[115]` (`[読]ウディタバージョン`) so Basic System
        // initialization (`if Sys[115] >= 220`) computes coordinate scales `CDB[18][97..=98]`.
        if game_config.extra_strings.len() >= 10 {
            350
        } else {
            314
        }
    } else {
        220
    }
}

pub(super) fn resolve_base_screen_scale(game_config: &GameConfig) -> u32 {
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
