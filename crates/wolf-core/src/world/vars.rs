use std::borrow::Cow;

use super::database_mutate::is_db_oob_error;
use super::expansion::expansion_key_for_string_addr;
use super::{
    DatabaseValue, MAX_STRING_BYTES, VarContext, WorldError, WorldState, wolf_dik_key_label,
    wolf_pad_button_label_localized, wolf_screen_size_class,
};
use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, StringVarAddress, VarAddress, WolfInteger, decode_address,
    decode_string_address, is_unmapped_numeric_address,
};
use crate::host::{Diagnostic, DiagnosticSeverity, ExecutionMode, push_diagnostic_dedup};

impl WorldState {
    /// Reads a numeric variable from any WOLF bank.
    pub fn read_number(&self, addr: VarAddress, ctx: VarContext) -> Result<i32, WorldError> {
        match addr {
            VarAddress::Global(idx) => Ok(self.globals.number(idx)),
            VarAddress::Event(slot) => {
                let event_id = ctx.event_id.ok_or(WorldError::MissingEventContext(slot))?;
                if let Some(origin_map) = ctx.map_id
                    && self
                        .active_map_id
                        .is_some_and(|active| active != origin_map)
                {
                    Ok(self
                        .map_events
                        .get(&(origin_map, event_id))
                        .map_or(0, |s| s.number(slot)))
                } else {
                    Ok(self.events.get(&event_id).map_or(0, |s| s.number(slot)))
                }
            }
            VarAddress::MapEvent { event, slot } => {
                Ok(self.events.get(&event).map_or(0, |s| s.number(slot)))
            }
            VarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                Ok(self.commons.number(key))
            }
            VarAddress::System(110) => Ok(self.rng.state() as i32),
            VarAddress::System(idx) => Ok(self.systems.number(idx)),
            VarAddress::RandomMax(max) => {
                let bound = (max.max(0) as u32).saturating_add(1);
                Ok((self.rng.state() % bound) as i32)
            }
            VarAddress::ActorProp { actor_slot, field } => {
                let actor_id = resolve_actor_slot(actor_slot, ctx);
                Ok(actor_id
                    .and_then(|id| self.actor_props.get(&id))
                    .and_then(|props| props.get(usize::from(field)).copied())
                    .unwrap_or(0))
            }
            VarAddress::Database(db) => match self.databases.read_number(db) {
                Ok(n) => Ok(n),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat && is_db_oob_error(&err) =>
                {
                    Ok(0)
                }
                Err(err) => Err(err),
            },
            VarAddress::String(str_addr) => {
                let text = self.read_string_with_ctx(str_addr, ctx)?;
                Ok(WolfInteger::parse_native_integer(&text)?)
            }
        }
    }

    /// Writes a numeric variable, applying GamePro `9E8230` system-variable clamping and
    /// key/pad collision exchange (`Sys[52..=57]`).
    pub fn write_number(
        &mut self,
        addr: VarAddress,
        value: i32,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        match addr {
            VarAddress::Global(idx) => {
                self.globals.set_number(idx, value);
                Ok(())
            }
            VarAddress::Event(slot) => {
                let event_id = ctx.event_id.ok_or(WorldError::MissingEventContext(slot))?;
                if let Some(origin_map) = ctx.map_id
                    && self
                        .active_map_id
                        .is_some_and(|active| active != origin_map)
                {
                    self.map_events
                        .entry((origin_map, event_id))
                        .or_default()
                        .set_number(slot, value);
                } else {
                    self.events
                        .entry(event_id)
                        .or_default()
                        .set_number(slot, value);
                }
                Ok(())
            }
            VarAddress::MapEvent { event, slot } => {
                self.events
                    .entry(event)
                    .or_default()
                    .set_number(slot, value);
                Ok(())
            }
            VarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                self.commons.set_number(key, value);
                Ok(())
            }
            VarAddress::System(idx) => self.write_system_number(idx, value),
            VarAddress::RandomMax(_) | VarAddress::ActorProp { .. } => Ok(()),
            VarAddress::Database(db) => {
                match self
                    .databases
                    .write_mutable(db, DatabaseValue::Number(value))
                {
                    Ok(()) => Ok(()),
                    Err(err)
                        if self.execution_mode == ExecutionMode::Compat
                            && is_db_oob_error(&err) =>
                    {
                        push_diagnostic_dedup(
                            &mut self.pending_compat_diagnostics,
                            Diagnostic::new(
                                DiagnosticSeverity::Warning,
                                "DB_WRITE_DEGRADED",
                                format!(
                                    "DB numeric write to {db:?} degraded in compat mode: {err}"
                                ),
                                None,
                            ),
                        );
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            }
            VarAddress::String(str_addr) => Err(WorldError::Arithmetic(
                ArithmeticError::StringAddressNotNumeric(encode_string_addr_hint(str_addr)),
            )),
        }
    }

    /// Computes native WOLF default screen coordinates for `Sys[1..=4]` when initialized at boot
    /// or reset to `-1` (`Circle.exe` `0x43f958`, `A_Long_Stroll.exe` `0x43e0d4`, `Drago Noka` `0x44551f`):
    /// - `Sys[1]` = `tile_size / 2` (`8` @16px, `16` @32px, `20` @40px)
    /// - `Sys[2]` = `floor(tile_size * 9.5)` = `(tile_size * 19) / 2` (`152` @16px, `304` @32px, `380` @40px)
    /// - `Sys[3]` = `tile_size * 10` (`160` @16px, `320` @32px, `400` @40px)
    /// - `Sys[4]` = `170 / screen_divisor` (`85` when viewport is `320×240`, `170` otherwise)
    pub fn default_ui_coord(&self, idx: i32) -> i32 {
        let raw_tile = self.systems.number(118);
        let tile = if raw_tile > 0 { raw_tile } else { 32 };
        let vw = self.systems.number(116).max(1);
        let vh = self.systems.number(117).max(1);
        let custom_res = self.modern_ui_layout;
        let small_screen = vw == 320 && vh == 240;
        match idx {
            1 => tile / 2,
            2 => (tile * 19) / 2,
            3 => tile * 10,
            4 => {
                if small_screen {
                    85
                } else {
                    170
                }
            }
            // IDA `sub_949380`: `Sys[5]` pause cursor X & `Sys[6]` pause cursor Y offset.
            5 => {
                if custom_res {
                    vw / 2
                } else {
                    tile * 10
                }
            }
            6 => {
                if custom_res {
                    ((vh as f64) * 4.3 / 15.0) as i32
                } else {
                    ((tile as f64) * 4.3) as i32
                }
            }
            _ => 0,
        }
    }

    /// Native WOLF keyboard-input text coordinates (`Sys[40]` X, `Sys[41]` Y): `(75, 200)` at
    /// `640x480`, proportionally scaled across resolution tiers (`320x240 => (37, 100)`,
    /// `800x600 => (93, 250)`).
    pub fn default_keyboard_input_coord(&self, axis: u8) -> i32 {
        let vw = self.systems.number(116).max(1);
        let vh = self.systems.number(117).max(1);
        match axis {
            0 => (75 * vw) / 640,
            1 => (200 * vh) / 480,
            _ => 0,
        }
    }

    /// Native WOLF 2.30+ (`GamePro.exe` `0x95c018..0x95c074` / `sub_949380`) default
    /// `Sys[26]`/`Sys[27]` choice window padding: `-999` on `< 230`, `(min(vw, vh) / 30) / scale`
    /// when `Game.dat configuration[35] == 1` (`modern_ui_layout`), and `14 / scale` otherwise.
    pub fn default_choice_margin(&self, base_draw_scale: u32) -> i32 {
        let eff_ver = self.effective_behavior_version();
        if eff_ver > 0 && eff_ver < 230 {
            return -999;
        }
        let scale = base_draw_scale.max(1) as i32;
        if self.modern_ui_layout {
            let vw = self.systems.number(116).max(1);
            let vh = self.systems.number(117).max(1);
            (vw.min(vh) / 30) / scale
        } else {
            14 / scale
        }
    }

    /// Initializes native WOLF boot defaults on `self.systems` (`Sys[1..=4]`, `Sys[8..=11]`,
    /// `Sys[14..=20]`, `Sys[25]`, `Sys[31..=32]`, `Sys[37]`, `Sys[52..=57]`, `Sys[61]`, `Sys[65]`,
    /// `Sys[74]`, `Sys[84]`, `Sys[87..=91]`, `Sys[100..=102]`, `Sys[111]`, `Sys[116..=118]`,
    /// `Sys[125]`, `Sys[129..=130]`, and `SysS[1..=6]`).
    ///
    /// Used when synthesizing a fresh default `WorldState` (e.g. `op=222` targeting an absent
    /// settings/save file such as `SaveData99.sav`) so subsequent `op=221` reads never return
    /// zeroed key bindings (`Sys[52..=57]`) or muted audio volumes (`Sys[100..=102]`).
    pub fn apply_native_boot_sys_defaults(&mut self, viewport: [u32; 2], tile_size: i32) {
        let vw = viewport[0].max(1);
        let vh = viewport[1].max(1);
        let effective_tile = if tile_size > 0 { tile_size } else { 32 };
        let screen_size_class = wolf_screen_size_class([vw, vh]);
        let default_sys8 = if vw >= 800 {
            28
        } else if vw >= 640 {
            22
        } else {
            12
        };

        self.systems.set_number(116, vw as i32);
        self.systems.set_number(117, vh as i32);
        self.systems.set_number(118, effective_tile);
        for idx in 1..=6 {
            let resolved = self.default_ui_coord(idx);
            self.systems.set_number(idx, resolved);
        }
        let choice_margin = self.default_choice_margin(if vw == 320 && vh == 240 { 2 } else { 1 });
        self.systems.set_number(26, choice_margin);
        self.systems.set_number(27, choice_margin);
        self.systems.set_number(7, 0);
        self.systems.set_number(8, default_sys8);
        self.systems.set_number(9, 120);
        self.systems.set_number(10, 1);
        self.systems.set_number(11, 1_000_000);
        self.systems.set_number(14, 1);
        self.systems.set_number(15, 25);
        self.systems.set_number(16, 15);
        self.systems.set_number(17, -1);
        self.systems.set_number(18, -1);
        self.systems.set_number(19, -1);
        self.systems.set_number(20, -1);
        self.systems.set_number(22, 0);
        self.systems.set_number(25, -1);
        self.systems.set_number(31, 60);
        self.systems.set_number(32, 60);
        self.systems.set_number(37, 1);
        self.systems
            .set_number(40, self.default_keyboard_input_coord(0));
        self.systems
            .set_number(41, self.default_keyboard_input_coord(1));
        self.systems.set_number(42, 1);
        for (slot, code) in [
            (52_i32, 144_i32),
            (53, 145),
            (54, 146),
            (55, 301),
            (56, 302),
            (57, 303),
        ] {
            self.systems.set_number(slot, code);
        }
        self.systems.set_number(61, -1);
        self.systems.set_number(62, 0);
        self.systems.set_number(63, 0);
        self.systems.set_number(64, 0);
        self.systems.set_number(65, 255);
        self.systems.set_number(66, -1);
        self.systems.set_number(67, 0);
        self.systems.set_number(68, 0);
        self.systems.set_number(74, 1);
        self.systems.set_number(84, screen_size_class);
        self.systems.set_number(85, 0);
        for slot in 87..=91 {
            self.systems.set_number(slot, -1);
        }
        for slot in 100..=102 {
            self.systems.set_number(slot, 100);
        }
        self.systems.set_number(111, 1);
        self.systems.set_number(113, 0);
        self.systems.set_number(120, 0);
        self.systems.set_number(125, 5);
        self.systems.set_number(129, 100);
        self.systems.set_number(130, 100);
        self.systems.set_number(131, 0);
        self.systems.set_number(132, 0);
        self.systems.set_number(134, 1);
        self.systems.set_number(135, 1);
        self.systems.set_number(136, 0);
        self.systems.set_number(140, 0);
        self.systems.set_number(143, 0);
        self.systems.set_number(146, 1);
        self.systems.set_number(150, 0);
        self.systems.set_number(163, 1);
        for (slot, label) in [
            (1_i32, Cow::Borrowed("Z")),
            (2, Cow::Borrowed("X")),
            (3, Cow::Borrowed("C")),
            (4, self.resolve_pad_button_label(301)),
            (5, self.resolve_pad_button_label(302)),
            (6, self.resolve_pad_button_label(303)),
            (52, Cow::Borrowed("Data/")),
            (73, Cow::Borrowed("BasicData")),
            (76, Cow::Borrowed("Japanese")),
        ] {
            if self.systems.string(slot).is_empty() {
                let _ = self.systems.set_string(slot, label.into_owned());
            }
        }
    }

    /// Applies IDA-verified `9E8230` / WOLF 3.72 `sub_9CF060` clamping, read-only guards,
    /// and key/pad collision exchange rules for `Sys[idx]` writes.
    pub fn write_system_number(&mut self, idx: i32, value: i32) -> Result<(), WorldError> {
        // Read-only telemetry & Game.dat config slots (`sub_9CF060` -> `def_9CF087` silent no-op).
        if matches!(
            idx,
            12 | 13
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
                | 155..=160
        ) {
            return Ok(());
        }
        if (1..=4).contains(&idx) && value == -1 {
            let resolved = self.default_ui_coord(idx);
            self.systems.set_number(idx, resolved);
            return Ok(());
        }
        if matches!(idx, 26 | 27) {
            let eff_ver = self.effective_behavior_version();
            if eff_ver > 0 && eff_ver < 230 {
                return Ok(());
            }
            self.systems.set_number(idx, value);
            return Ok(());
        }
        if idx == 34 {
            // `Sys[34]` (`ｷｬﾗ表示Y補正`, WOLF 3.72 `sub_9CF060`): clamped to `[1 - tile_px, 0]`.
            let raw_tile = self.systems.number(118);
            let tile = if raw_tile > 0 { raw_tile } else { 32 };
            self.systems.set_number(34, value.clamp(1 - tile, 0));
            return Ok(());
        }
        if idx == 136 {
            // `Sys[136]` (`精密ｳｨﾝﾄﾞｳ拡大率[0.1%]`, `-1` = auto -> `1000`, else `[100, 1_000_000]`).
            let clamped = if value < 0 {
                1000
            } else {
                value.clamp(100, 1_000_000)
            };
            self.systems.set_number(136, clamped);
            return Ok(());
        }
        if idx == 138 {
            if (0..=2).contains(&value) {
                self.systems.set_number(idx, value);
            }
            return Ok(());
        }
        if (52..=57).contains(&idx) {
            // GamePro.exe `0x9b15e0` (`0x9b1632..0x9b163e` pad, `0x9b18fa..0x9b190d` keyboard) &
            // IDA `sub_9A57D0` / `sub_93FBD0`: invalid key/pad codes are ignored; valid writes
            // swap collisions within the group and immediately sync `SysS[1..=6]` display labels.
            let group_base = if idx < 55 { 52 } else { 55 };
            let valid = if group_base == 52 {
                (100..=355).contains(&value)
            } else {
                (301..=320).contains(&value)
            };
            if !valid {
                return Ok(());
            }
            let old = self.systems.number(idx);
            for other in group_base..group_base + 3 {
                if other != idx && self.systems.number(other) == value {
                    self.systems.set_number(other, old);
                    self.sync_binding_label(other, old);
                }
            }
            self.systems.set_number(idx, value);
            self.sync_binding_label(idx, value);
            return Ok(());
        }
        if idx == 110 {
            // Native `942820` / `SetSysVar(110)`: sync Park–Miller RNG seed (`1..=2_147_483_646`).
            let raw = (value as u32) % 2_147_483_647;
            let seed = if raw == 0 { 1 } else { raw };
            self.rng.set_state(seed);
            self.systems.set_number(110, seed as i32);
            return Ok(());
        }
        if idx == 71 || idx == 72 {
            self.systems.set_number(idx, value);
            let slot = self.script_mouse_override.get_or_insert([None, None]);
            slot[(idx - 71) as usize] = Some(value);
            return Ok(());
        }
        if idx == 93 {
            self.dirty_audio_sys_vars |= 0x10;
        } else if idx == 94 {
            self.dirty_audio_sys_vars |= 0x20;
        } else if (95..=98).contains(&idx) {
            self.dirty_audio_sys_vars |= 1u8 << (idx - 95);
        }
        if (104..=105).contains(&idx) {
            self.dirty_camera_sys_vars |= 1u8 << (idx - 104);
        }
        let normalized = match idx {
            5 | 6 | 36 | 40 | 41 => i32::from(value as i16),
            33 => value.clamp(0, 2),
            38 | 42 => value.clamp(0, 3),
            75 | 122 | 127 | 134 | 135 | 140 | 150 | 163 => value.clamp(0, 1),
            93 | 94 => value.clamp(-255, 255),
            100..=102 => value.max(0),
            125 => value.clamp(1, 10),
            _ => value,
        };
        self.systems.set_number(idx, normalized);
        if idx == 75 || idx == 83 {
            // Native `Game.exe` `0x442301..0x442506`: `Sys[75]` (UTC/GMT mode) & `Sys[83]` (signed
            // seconds offset) immediately affect subsequent same-tick reads of `Sys[77..=82]`.
            self.refresh_clock_sys_vars();
        }
        Ok(())
    }

    /// Resolves the engine-synthesized gamepad button display label for `code` (`301..=320`),
    /// honoring an active [`crate::text_hook::TextHook`] before falling back to
    /// [`wolf_pad_button_label_localized`].
    pub fn resolve_pad_button_label(&self, code: i32) -> Cow<'static, str> {
        if let Some(mapped) = self
            .text_hook
            .as_deref()
            .and_then(|hook| hook.resolve_pad_button_label(code, self.ascii_ui_labels))
        {
            return Cow::Owned(mapped);
        }
        Cow::Borrowed(wolf_pad_button_label_localized(code, self.ascii_ui_labels))
    }

    /// Refreshes `SysS[4..=6]` gamepad button display labels from `Sys[55..=57]` (`301..=320`)
    /// so mounting or clearing a [`crate::text_hook::TextHook`] takes effect immediately even when
    /// scripts read `SysS[4..=6]` without rewriting `Sys[55..=57]`.
    pub fn refresh_pad_binding_labels(&mut self) {
        for sys_idx in 55..=57 {
            let code = self.systems.number(sys_idx);
            if (301..=320).contains(&code) {
                self.sync_binding_label(sys_idx, code);
            }
        }
    }

    /// Synchronizes `SysS[1..=6]` (`キー/パッド設定表示名`) from a `Sys[52..=57]` key/pad code.
    pub fn sync_binding_label(&mut self, sys_idx: i32, code: i32) {
        let label = if (52..=54).contains(&sys_idx) && (100..=355).contains(&code) {
            Cow::Borrowed(wolf_dik_key_label((code - 100) as u8))
        } else if (55..=57).contains(&sys_idx) && (301..=320).contains(&code) {
            self.resolve_pad_button_label(code)
        } else {
            return;
        };
        let _ = self.systems.set_string(sys_idx - 51, label.into_owned());
    }

    /// Returns effective behavior version (`動作バージョン調整`, `Game.exe` `dword_A8890C`),
    /// preferring `Game.dat` `behavior_version` and falling back to `Sys[115]`.
    pub fn effective_behavior_version(&self) -> i32 {
        self.behavior_version
            .map_or_else(|| self.systems.number(115), i32::from)
    }

    /// Updates `Sys[77..=82]` (`Year`, `Month`, `Day`, `Hour`, `Minute`, `Second`) from the
    /// optional host wall clock (`wall_clock_utc_secs`) when configured, or from the deterministic
    /// base clock (`tick_count / 60` seconds since `2026-01-01 00:00:00 UTC`) otherwise.
    pub fn sync_deterministic_clock(&mut self, tick_count: u64) {
        const UNIX_EPOCH_2026_SECS: i64 = 20_454 * 86_400;
        self.clock_base_secs = match self.wall_clock_utc_secs {
            Some(utc_secs) => utc_secs.saturating_sub(UNIX_EPOCH_2026_SECS),
            None => (tick_count / 60) as i64,
        };
        self.refresh_clock_sys_vars();
    }

    /// Configures real host wall-clock time (`unix_utc_secs` since `1970-01-01 00:00:00 UTC`,
    /// `local_tz_offset_secs` east of UTC) and immediately refreshes `Sys[77..=82]`.
    pub fn set_wall_clock(&mut self, unix_utc_secs: i64, local_tz_offset_secs: i32) {
        self.wall_clock_utc_secs = Some(unix_utc_secs);
        self.local_tz_offset_secs = local_tz_offset_secs;
        self.sync_deterministic_clock(0);
    }

    /// Recomputes `Sys[77..=82]` from `clock_base_secs + Sys[83]` (honoring `Sys[75]` UTC vs
    /// `local_tz_offset_secs` & `Sys[83]` offset per native `Game.exe` `0x442301..0x442506`
    /// without touching the OS wall clock).
    pub fn refresh_clock_sys_vars(&mut self) {
        // Epoch `2026-01-01 00:00:00` corresponds to civil day `20_454` since `1970-01-01`.
        const EPOCH_2026_DAYS: i64 = 20_454;
        let offset_secs = i64::from(self.systems.number(83));
        let tz_secs = if self.systems.number(75) != 0 {
            0
        } else {
            i64::from(self.local_tz_offset_secs)
        };
        let shifted = self
            .clock_base_secs
            .saturating_add(offset_secs)
            .saturating_add(tz_secs);
        let day_offset = shifted.div_euclid(86_400);
        let secs_in_day = shifted.rem_euclid(86_400);
        let hour = (secs_in_day / 3_600) as i32;
        let min = ((secs_in_day % 3_600) / 60) as i32;
        let sec = (secs_in_day % 60) as i32;
        // Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian for any signed day).
        let z = EPOCH_2026_DAYS.saturating_add(day_offset) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let mut year = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as i32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
        if month <= 2 {
            year += 1;
        }
        self.systems.set_number(77, year as i32);
        self.systems.set_number(78, month);
        self.systems.set_number(79, day);
        self.systems.set_number(80, hour);
        self.systems.set_number(81, min);
        self.systems.set_number(82, sec);
    }

    /// Reads a string variable (`S[n]`, `SysS[n]`, common self `5..=9`, or actor graphic `9_1xx_xx9`).
    pub fn read_string(&self, addr: StringVarAddress) -> Result<String, WorldError> {
        self.read_string_with_ctx(addr, VarContext::default())
    }

    /// Returns `true` if `SysS[idx]` (`9_900_000 + idx`) is a native WOLF `[読]` read-only system
    /// string slot whose script writes must be ignored so they cannot pollute runtime state or saves.
    pub const fn is_readonly_system_string(idx: i32) -> bool {
        matches!(
            idx,
            19 | 22 | 25 | 33 | 34 | 40..=49 | 52 | 54 | 55 | 70 | 71 | 73 | 75 | 76 | 79 | 80 | 82
        )
    }

    /// Reads `SysS[idx]` including live on-demand state such as `SysS[55]` (`[読]Ev実行経路`).
    pub fn read_system_string(&self, idx: i32) -> String {
        if idx == 55
            && let Some(loc) = &self.current_exec_location
        {
            return loc.format_sys_s55();
        }
        self.systems.string(idx).to_owned()
    }

    /// Reads a string variable with active event context for `9_190_009` ("this event" graphic),
    /// retroactively expanding any string marked dirty while `Sys[150] == 1` once `Sys[150] == 0`.
    pub fn read_string_with_ctx(
        &self,
        addr: StringVarAddress,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        let raw = match addr {
            StringVarAddress::Global(idx) => self.globals.string(idx).to_owned(),
            StringVarAddress::System(idx) => self.read_system_string(idx),
            StringVarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                self.commons.string(key).to_owned()
            }
            StringVarAddress::ActorGraphic(actor_slot) => {
                let actor_id = resolve_actor_slot(actor_slot, ctx);
                actor_id
                    .and_then(|id| self.actor_graphics.get(&id))
                    .cloned()
                    .unwrap_or_default()
            }
        };
        if self.systems.number(150) == 0
            && self.dirty_unexpanded_strings.contains(&addr)
            && raw.contains('\\')
        {
            let cleaned = raw.replace('\r', "");
            let mut visiting = Vec::new();
            if let Some(key) = expansion_key_for_string_addr(addr) {
                visiting.push(key);
            }
            return self.expand_text_with_stack(&cleaned, ctx, &mut visiting, 0);
        }
        Ok(raw)
    }

    /// Materializes any dirty unexpanded string written while `Sys[150] == 1` once `Sys[150] == 0`,
    /// persisting the expanded result back into storage and clearing its dirty flag (`sub_9EB7A0`).
    pub fn flush_dirty_string_if_needed(
        &mut self,
        addr: StringVarAddress,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        if self.systems.number(150) == 0 && self.dirty_unexpanded_strings.contains(&addr) {
            let expanded = self.read_string_with_ctx(addr, ctx)?;
            self.write_string_with_ctx(addr, expanded, ctx)?;
        }
        Ok(())
    }

    /// Writes a string variable (`S[n]`, `SysS[n]`, common self `5..=9`, or actor graphic `9_1xx_xx9`).
    pub fn write_string(
        &mut self,
        addr: StringVarAddress,
        value: String,
    ) -> Result<(), WorldError> {
        self.write_string_with_ctx(addr, value, VarContext::default())
    }

    /// Writes a string variable with active event context so `9_190_009` ("this event" graphic)
    /// resolves against `ctx.event_id` and queues live [`crate::scene::MapScene`] updates
    /// (`Game.exe` `sub_43C920` `0x43d324..0x43d3f0` + `sub_47E790`).
    pub fn write_string_with_ctx(
        &mut self,
        addr: StringVarAddress,
        value: String,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        check_string_limit(&value)?;
        self.active_slice_vars.remove(&addr);
        self.translated_string_vars.remove(&addr);
        if self.systems.number(150) != 0 {
            self.dirty_unexpanded_strings.insert(addr);
        } else {
            self.dirty_unexpanded_strings.remove(&addr);
        }
        match addr {
            StringVarAddress::Global(idx) => self.globals.set_string(idx, value),
            StringVarAddress::System(idx) => {
                if Self::is_readonly_system_string(idx) {
                    self.dirty_unexpanded_strings.remove(&addr);
                    return Ok(());
                }
                self.systems.set_string(idx, value.clone())?;
                // Sync party member graphic writes `SysS[10..=15]` (`主人公` / `仲間1..5`) onto
                // live `MapScene` actors (`-2` player, `-3..=-7` followers).
                if (10..=15).contains(&idx) {
                    let actor_id = if idx == 10 { -2 } else { -(idx - 8) };
                    self.actor_graphics.insert(actor_id, value.clone());
                    self.pending_actor_graphic_writes.push((actor_id, value));
                }
                Ok(())
            }
            StringVarAddress::Common { common_id, slot } => {
                let key = common_flat_key(common_id, slot)?;
                self.commons.set_string(key, value)
            }
            StringVarAddress::ActorGraphic(actor_slot) => {
                if let Some(actor_id) = resolve_actor_slot(actor_slot, ctx) {
                    self.actor_graphics.insert(actor_id, value.clone());
                    self.pending_actor_graphic_writes.push((actor_id, value));
                }
                Ok(())
            }
        }
    }

    /// Resolves a raw WOLF numeric operand: `< 1_000_000` is a literal integer, `>= 1_000_000`
    /// is resolved as a variable address in `ctx`.
    ///
    /// In [`ExecutionMode::Compat`], reading a relative common-self variable (`1_600_000..=1_699_999`)
    /// outside a common event (`ctx.common_event == None`) or an unmapped numeric address gap
    /// (`[4_000_000..8_000_000)` / `[9_200_000..1_000_000_000)` excl. `9_9xx`/`15_xxx`, IDA `sub_9CB460`)
    /// degrades cleanly to `0`, matching native WOLF.
    pub fn resolve_operand(&self, raw: i32, ctx: VarContext) -> Result<i32, WorldError> {
        if raw < 1_000_000 {
            return Ok(raw);
        }
        match decode_address(raw, ctx.common_event) {
            Ok(addr) => self.read_number(addr, ctx),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                Ok(0)
            }
            Err(ArithmeticError::InvalidAddress(a))
                if self.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(a) =>
            {
                Ok(0)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Mutable variant of [`Self::resolve_operand`] that advances [`Self::rng`] when evaluating
    /// inline random operands (`8_000_000..=8_999_999`) and records aggregated compat diagnostics
    /// when reading unmapped numeric address gaps (`sub_9CB460`).
    pub fn resolve_operand_mut(&mut self, raw: i32, ctx: VarContext) -> Result<i32, WorldError> {
        if raw < 1_000_000 {
            return Ok(raw);
        }
        let addr = match decode_address(raw, ctx.common_event) {
            Ok(addr) => addr,
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                return Ok(0);
            }
            Err(ArithmeticError::InvalidAddress(a))
                if self.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(a) =>
            {
                self.record_unmapped_numeric_diag(a, "read");
                return Ok(0);
            }
            Err(err) => return Err(err.into()),
        };
        if let VarAddress::RandomMax(max) = addr {
            return Ok(self.rng.random_inclusive(0, max.max(0))?);
        }
        self.read_number(addr, ctx)
    }

    pub(crate) fn record_unmapped_numeric_diag(&mut self, addr: i32, op_kind: &str) {
        let bank = addr / 1_000_000;
        push_diagnostic_dedup(
            &mut self.pending_compat_diagnostics,
            Diagnostic::new(
                DiagnosticSeverity::Warning,
                "UNMAPPED_NUMERIC_ADDRESS",
                format!(
                    "unmapped WOLF numeric address bank {bank}M ({op_kind}) ignored in compat mode"
                ),
                None,
            ),
        );
    }

    /// Mutable counterpart to [`Self::read_encoded_as_text`] that advances [`Self::rng`] when
    /// reading an inline random address (`8_000_000..=8_999_999`, #94).
    pub fn read_encoded_as_text_mut(
        &mut self,
        encoded: i32,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        if let Some(db) = DatabaseAddress::decode(encoded) {
            return match self.databases.read_text(db) {
                Ok(text) => Ok(text),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat && is_db_oob_error(&err) =>
                {
                    Ok(String::new())
                }
                Err(err) => Err(err),
            };
        }
        match decode_string_address(encoded, ctx.common_event) {
            Ok(str_addr) => return self.read_string_with_ctx(str_addr, ctx),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                return Ok(String::new());
            }
            Err(_) => {}
        }
        match decode_address(encoded, ctx.common_event) {
            Ok(VarAddress::RandomMax(max)) => {
                Ok(self.rng.random_inclusive(0, max.max(0))?.to_string())
            }
            Ok(addr) => Ok(self.read_number(addr, ctx)?.to_string()),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                Ok("0".to_owned())
            }
            Err(ArithmeticError::InvalidAddress(a))
                if self.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(a) =>
            {
                Ok("0".to_owned())
            }
            Err(ArithmeticError::InvalidAddress(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                Ok("<<ERROR>>".to_owned())
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Resolves a raw WOLF encoded address into text (for string operands / expansion).
    ///
    /// In [`ExecutionMode::Compat`], out-of-bounds DB addresses, relative common-self
    /// variables (`1_600_000..=1_699_999`) read outside a common event (`ctx.common_event == None`),
    /// and unmapped numeric address gaps degrade cleanly to `""` / `"0"`, matching native WOLF.
    pub fn read_encoded_as_text(
        &self,
        encoded: i32,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        if let Some(db) = DatabaseAddress::decode(encoded) {
            return match self.databases.read_text(db) {
                Ok(text) => Ok(text),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat && is_db_oob_error(&err) =>
                {
                    Ok(String::new())
                }
                Err(err) => Err(err),
            };
        }
        match decode_string_address(encoded, ctx.common_event) {
            Ok(str_addr) => return self.read_string_with_ctx(str_addr, ctx),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                return Ok(String::new());
            }
            Err(_) => {}
        }
        match decode_address(encoded, ctx.common_event) {
            Ok(addr) => Ok(self.read_number(addr, ctx)?.to_string()),
            Err(ArithmeticError::MissingCommonContext(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                Ok("0".to_owned())
            }
            Err(ArithmeticError::InvalidAddress(a))
                if self.execution_mode == ExecutionMode::Compat
                    && is_unmapped_numeric_address(a) =>
            {
                Ok("0".to_owned())
            }
            Err(ArithmeticError::InvalidAddress(_))
                if self.execution_mode == ExecutionMode::Compat =>
            {
                // Native Game.exe 3.72 `sub_9CC2F0` (`0x9cc46a`) / `woditor.wasm:f2854`:
                // unmapped or negative string-arg addresses (e.g. `0x8C00B100` / `0x8C005BA4`)
                // silently return literal `"<<ERROR>>"` without faulting.
                Ok("<<ERROR>>".to_owned())
            }
            Err(err) => Err(err.into()),
        }
    }
}

pub(super) fn parse_nonneg_index(payload: &str, max: i32) -> Result<i32, WorldError> {
    let trimmed = payload.trim();
    // Native C++ WOLF parses `\v[...]` / `\cself[...]` / `\self[...]` / `\sys[...]` indices
    // via `atoi`/`strtol` (consumes leading ASCII digits and ignores trailing punctuation typos
    // such as `\cself[10:]` while still rejecting empty, negative, or non-numeric prefixes).
    let digits_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return Err(WorldError::Expansion(format!(
            "invalid non-negative variable index {payload:?}"
        )));
    }
    let idx = trimmed[..digits_len]
        .parse::<i32>()
        .map_err(|_| WorldError::Expansion(format!("variable index overflow: {payload:?}")))?;
    if idx > max {
        return Err(WorldError::Expansion(format!(
            "variable index {idx} exceeds limit {max}"
        )));
    }
    Ok(idx)
}

pub(super) fn common_flat_key(common_id: u32, slot: u8) -> Result<i32, WorldError> {
    let flat = common_id
        .checked_mul(100)
        .and_then(|base| base.checked_add(u32::from(slot)))
        .filter(|&v| v < 1_000_000)
        .ok_or(WorldError::Arithmetic(
            ArithmeticError::CommonAddressOverflow,
        ))?;
    Ok(flat as i32)
}

pub(crate) fn resolve_actor_slot(actor_slot: i32, ctx: VarContext) -> Option<i32> {
    match actor_slot {
        8000 => Some(-2),
        8001..=8005 => Some(-(actor_slot - 8000 + 2)),
        9000 => ctx.event_id.map(|id| id as i32),
        0..8000 => Some(actor_slot),
        _ => None,
    }
}

pub(super) fn encode_string_addr_hint(addr: StringVarAddress) -> i32 {
    match addr {
        StringVarAddress::Global(idx) => 3_000_000 + idx,
        StringVarAddress::System(idx) => 9_900_000 + idx,
        StringVarAddress::Common { common_id, slot } => {
            15_000_000 + (common_id as i32) * 100 + i32::from(slot)
        }
        StringVarAddress::ActorGraphic(actor_slot) => 9_100_000 + actor_slot * 10 + 9,
    }
}

pub(super) fn check_string_limit(s: &str) -> Result<(), WorldError> {
    if s.len() > MAX_STRING_BYTES {
        return Err(WorldError::StringLimit {
            limit: MAX_STRING_BYTES,
        });
    }
    Ok(())
}

/// Computes Shift-JIS / CP932 byte length for legacy non-UTF-8 WOLF games (`<<GET_STRING_BYTE_COUNT>>`).
pub(super) fn wolf_cp932_byte_len(s: &str) -> usize {
    s.chars()
        .map(|ch| {
            if ch.is_ascii() || ('\u{FF61}'..='\u{FF9F}').contains(&ch) {
                1
            } else {
                2
            }
        })
        .sum()
}
