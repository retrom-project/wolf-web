use super::queries_image::read_save_store_media;
use super::text_utils::{
    extract_slash_tag, normalize_virtual_save_path, parse_tag_int, resolve_vfs_candidate,
    wolf_auto_return_string_width_count, wolf_auto_return_string_width_px, wolf_cut_line_string,
    wolf_cut_string_bytes, wolf_cut_string_width_count, wolf_string_width_count,
};
use super::vars::wolf_cp932_byte_len;
use super::{SpecialQueryContext, VarContext, WorldError, WorldState};
use crate::arithmetic::{DatabaseKind, WolfInteger};
use crate::host::{AssetHost, Diagnostic, DiagnosticSeverity, SaveStore, push_diagnostic_dedup};

impl WorldState {
    pub(super) fn eval_122_special_query(
        &mut self,
        dst_raw: i32,
        query: &str,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
        query_ctx: &mut SpecialQueryContext<'_>,
    ) -> Result<bool, WorldError> {
        if let Some(stripped) = query.strip_prefix("<<GET_FILE_EXIST>>") {
            self.eval_122_file_exists(dst_raw, stripped, ctx, save_store, assets.as_deref())?;
            return Ok(true);
        }
        if let Some(stripped) = query.strip_prefix("<<GET_DIRECTORY_EXIST>>") {
            self.eval_122_dir_exists(
                dst_raw,
                stripped,
                ctx,
                save_store.as_deref(),
                assets.as_deref(),
            )?;
            return Ok(true);
        }
        if self.eval_122_event_query(dst_raw, query, ctx, query_ctx)? {
            return Ok(true);
        }
        if self.eval_122_meta_and_introspect_query(dst_raw, query, ctx, query_ctx)? {
            return Ok(true);
        }
        if self.eval_122_string_measure_query(dst_raw, query, ctx, assets.as_deref_mut())? {
            return Ok(true);
        }
        self.eval_122_media_xy_path_query(dst_raw, query, ctx, save_store, assets, query_ctx)
    }

    fn eval_122_event_query(
        &mut self,
        dst_raw: i32,
        query: &str,
        ctx: VarContext,
        query_ctx: &mut SpecialQueryContext<'_>,
    ) -> Result<bool, WorldError> {
        if let Some((with_layer, rest)) = query
            .strip_prefix("<<GET_MAPEV_FILENAME_WITH_LAYER>>")
            .map(|r| (true, r))
            .or_else(|| {
                query
                    .strip_prefix("<<GET_MAPEV_FILENAME>>")
                    .map(|r| (false, r))
            })
        {
            // WOLF 3.72 `sub_A14BB0` (`0xA16122` / `0xA163AA`): `id <= -2` looks up Player (`-2`) /
            // Party (`-3..=-7`), `id >= 0` looks up MapEvent `id`, `-1` or missing actors yield
            // `<<NotFound>>`. Tile events emit `"<TILE><tile_id+32>"`, multi-layer actors join
            // with `"\n"`, and `_WITH_LAYER` prefixes each line with `"<layer>:"`.
            let id = WolfInteger::parse_native_integer(rest.trim()).unwrap_or(-1);
            let result = if id <= -2 || id >= 0 {
                if let Some(sc) = query_ctx.scene.as_deref() {
                    match sc.actor_overlay_layers(id) {
                        Some(layers) if !layers.is_empty() => {
                            if with_layer {
                                layers
                                    .into_iter()
                                    .map(|(layer, gfx)| format!("{layer}:{gfx}"))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            } else {
                                layers
                                    .into_iter()
                                    .map(|(_, gfx)| gfx)
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            }
                        }
                        Some(_) => String::new(),
                        None => "<<NotFound>>".to_owned(),
                    }
                } else {
                    match self.actor_graphics.get(&id) {
                        Some(gfx) if with_layer => format!("0:{gfx}"),
                        Some(gfx) => gfx.clone(),
                        None => "<<NotFound>>".to_owned(),
                    }
                }
            } else {
                "<<NotFound>>".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_MAPEVENT_NAME_FROM_ID>>") {
            // GamePro.exe `0xa1b228..0xa1b2af` & `0xa1b99f`: looks up MapEvent `id`'s name,
            // returning `<<NotFound>>` when absent or negative.
            let trimmed = rest.trim();
            let result = if trimmed.is_empty() {
                "<<NotFound>>".to_owned()
            } else {
                WolfInteger::parse_native_integer(trimmed)
                    .ok()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(|id| self.actor_names.get(&id))
                    .cloned()
                    .unwrap_or_else(|| "<<NotFound>>".to_owned())
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_MAPEVENT_ID_FROM_NAME>>") {
            // WOLF 3.72 `sub_A14BB0`: exact match over active map event names, returns decimal ID or "-1".
            let result = self
                .actor_names
                .iter()
                .find(|(_, name)| name.as_str() == rest)
                .map_or_else(|| "-1".to_owned(), |(&id, _)| id.to_string());
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<SET_EVENT_NAME_ID=") {
            let result = if let Some((id_str, new_name)) = rest.split_once(">>") {
                if let Ok(id_i32) = WolfInteger::parse_native_integer(id_str.trim())
                    && let Ok(id) = u32::try_from(id_i32)
                {
                    let updated = query_ctx
                        .scene
                        .as_deref_mut()
                        .map_or(self.actor_names.contains_key(&id), |sc| {
                            sc.set_event_name(id, new_name.to_owned())
                        });
                    if updated {
                        self.actor_names.insert(id, new_name.to_owned());
                        "1 <<OK>>".to_owned()
                    } else {
                        "<<NotFound>>".to_owned()
                    }
                } else {
                    "<<NotFound>>".to_owned()
                }
            } else {
                "<<ERROR>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_COMMONEVENT_ID_FROM_NAME>>") {
            // Game.exe 3.691 `0xa0cbb4..0xa0cc7b`: searches common events by exact display name,
            // returning decimal ID when found or `"-1"` (`0xc2f0ec`) when absent.
            let result = self
                .common_event_names
                .iter()
                .find(|(_, name)| name.as_str() == rest)
                .map_or_else(|| "-1".to_owned(), |(&id, _)| id.to_string());
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_COMMONEVENT_NAME_FROM_ID>>") {
            let trimmed = rest.trim();
            let result = if trimmed.is_empty() {
                "<<NotFound>>".to_owned()
            } else {
                WolfInteger::parse_native_integer(trimmed)
                    .ok()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(|id| self.common_event_names.get(&id))
                    .cloned()
                    .unwrap_or_else(|| "<<NotFound>>".to_owned())
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn eval_122_meta_and_introspect_query(
        &mut self,
        dst_raw: i32,
        query: &str,
        ctx: VarContext,
        query_ctx: &SpecialQueryContext<'_>,
    ) -> Result<bool, WorldError> {
        if query == "<<GET_TITLE>>" {
            let title = self.systems.string(60).to_owned();
            self.write_122_destination(dst_raw, title, ctx)?;
            return Ok(true);
        }
        if query == "<<GET_TITLE_PLUS>>" {
            let title_plus = self.systems.string(80).to_owned();
            self.write_122_destination(dst_raw, title_plus, ctx)?;
            return Ok(true);
        }
        if query == "<<GET_MS_VOICE_PLAYING>>" {
            self.write_122_destination(dst_raw, "0".to_owned(), ctx)?;
            return Ok(true);
        }
        if query == "<<GET_MS_VOICE_LIST>>" {
            self.write_122_destination(dst_raw, String::new(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<MS_VOICE_PLAY") {
            // WOLF 3.72 `sub_A14BB0` (`0xA1A6F0..0xA1AB3B`): SAPI 5 TTS synthesis & playback.
            // Parses optional `/VOL=`, `/SPEED=`, `/VOICE=`, `/ABS` + `>>text`; recognized
            // browser/headless no-op returning `"1"` with zero warning/error.
            let result = if let Some((opts, _utterance)) = rest.split_once(">>") {
                let opts_slashed = if opts.starts_with('/') {
                    opts.to_owned()
                } else {
                    format!("/{opts}")
                };
                let _vol = extract_slash_tag(&opts_slashed, "/VOL=")
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(100);
                let _speed = extract_slash_tag(&opts_slashed, "/SPEED=")
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                let _voice = extract_slash_tag(&opts_slashed, "/VOICE=");
                let _abs = opts_slashed.contains("/ABS");
                "1".to_owned()
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Picture / Tileset introspection (#36, #39) ---
        // Returning `"<<NotFound>>"` when a picture/tile slot is empty is normal native API
        // behavior (scripts explicitly test `== "<<NotFound>>"`), never a degraded warning.
        if let Some(rest) = query.strip_prefix("<<GET_FILENAME_FROM_PICTURE>>") {
            let pic_id = WolfInteger::parse_native_integer(rest.trim()).unwrap_or(-1);
            let result = query_ctx
                .pictures
                .and_then(|p| p.picture_filename_for_query(pic_id))
                .unwrap_or("<<NotFound>>")
                .to_owned();
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_TILE_FILENAME>>") {
            let slot = WolfInteger::parse_native_integer(rest.trim())
                .ok()
                .and_then(|v| usize::try_from(v).ok());
            let result = slot
                .and_then(|s| {
                    query_ctx
                        .scene
                        .as_deref()
                        .and_then(|sc| sc.tileset_slot_filename(s))
                })
                .unwrap_or("<<NotFound>>")
                .to_owned();
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Database schema introspection (`kalwud_372` `sub_A14BB0`) ---
        if let Some(rest) = query.strip_prefix("<<GET_ISNUMBER_") {
            let result = self.eval_122_get_isnumber(rest);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_TYPENUM_") {
            let result = self.eval_122_get_typenum(rest);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn eval_122_string_measure_query(
        &mut self,
        dst_raw: i32,
        query: &str,
        ctx: VarContext,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<bool, WorldError> {
        // --- WOLF 3.5+ String measurement & slicing (`kalwud_372` `sub_A14BB0`, #36) ---
        if let Some(rest) = query.strip_prefix("<<GET_STRING_WIDTH_COUNT>>") {
            self.write_122_destination(dst_raw, wolf_string_width_count(rest).to_string(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_STRING_BYTE_COUNT>>") {
            let byte_len = if self.is_utf8 {
                rest.len()
            } else {
                wolf_cp932_byte_len(rest)
            };
            self.write_122_destination(dst_raw, byte_len.to_string(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<CUT_STRING_WIDTH_COUNT=") {
            let result = if let Some((w_str, text)) = rest.split_once(">>") {
                let max_w = WolfInteger::parse_native_integer(w_str.trim())
                    .unwrap_or(0)
                    .max(0) as usize;
                wolf_cut_string_width_count(text, max_w)
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<CUT_STRING_") {
            let result = if let Some((bounds, text)) = rest.split_once(">>") {
                if let Some((s_str, e_str)) = bounds.split_once('_') {
                    let s = WolfInteger::parse_native_integer(s_str.trim()).unwrap_or(0);
                    let e = WolfInteger::parse_native_integer(e_str.trim()).unwrap_or(0);
                    wolf_cut_string_bytes(text, s, e)
                } else {
                    "<<Error>> Missing \"_\"".to_owned()
                }
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<CUT_LINE_STRING_") {
            let result = if let Some((bounds, text)) = rest.split_once(">>") {
                if let Some((s_str, e_str)) = bounds.split_once('_') {
                    let s = WolfInteger::parse_native_integer(s_str.trim()).unwrap_or(0);
                    let e = WolfInteger::parse_native_integer(e_str.trim()).unwrap_or(0);
                    wolf_cut_line_string(text, s, e)
                } else {
                    "<<Error>> Missing \"_\"".to_owned()
                }
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<AUTO_RETURN_STRING_WIDTH_COUNT=") {
            let result = if let Some((w_str, text)) = rest.split_once(">>") {
                let max_w = WolfInteger::parse_native_integer(w_str.trim())
                    .unwrap_or(0)
                    .max(0) as usize;
                wolf_auto_return_string_width_count(text, max_w)
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<AUTO_RETURN_STRING_WIDTH_PX=") {
            let result = if let Some((px_str, text)) = rest.split_once(">>") {
                let max_px = WolfInteger::parse_native_integer(px_str.trim())
                    .unwrap_or(0)
                    .max(0) as u32;
                let font_px = self.systems.number(36).clamp(8, 256) as u32;
                wolf_auto_return_string_width_px(text, max_px, font_px, assets)
            } else {
                "<<Error>> Missing \">>\"".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn eval_122_media_xy_path_query(
        &mut self,
        dst_raw: i32,
        query: &str,
        ctx: VarContext,
        mut save_store: Option<&mut (dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
        query_ctx: &mut SpecialQueryContext<'_>,
    ) -> Result<bool, WorldError> {
        // --- WOLF 3.5+ Image size, ARGB pixel & XY array load/save (#36, #39, #48) ---
        if let Some(raw_path) = query.strip_prefix("<<GET_IMAGE_SIZE>>") {
            let result = self.eval_122_get_image_size(
                raw_path,
                save_store.as_deref(),
                assets.as_deref_mut(),
            )?;
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<GET_IMAGE_ARGB_X=") {
            let result =
                self.eval_122_get_image_argb(rest, save_store.as_deref(), assets.as_deref_mut())?;
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<LOAD_IMAGE_TO_XY") {
            let result =
                self.eval_122_load_image_to_xy(rest, save_store.as_deref(), assets.as_deref_mut())?;
            self.maybe_record_122_degraded_diag(query, &result, true);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<SAVE_PNG_FROM_XY") {
            let result =
                self.eval_122_save_png_from_xy(rest, save_store.as_deref_mut(), assets.as_deref())?;
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Dynamic MapEvent creation / deletion (#36, #48) ---
        if let Some(rest) = query.strip_prefix("<<MAKE_EVENT_X=") {
            let result = self.eval_122_make_event(rest, ctx, query_ctx.scene.as_deref_mut());
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<DELETE_EVENT_ID>>") {
            let ev_id = WolfInteger::parse_native_integer(rest.trim()).unwrap_or(-1);
            let result = if let Some(sc) = query_ctx.scene.as_deref_mut() {
                match sc.delete_dynamic_event(ev_id) {
                    Ok(deleted_id) => {
                        self.actor_names.remove(&deleted_id);
                        self.actor_graphics.remove(&(deleted_id as i32));
                        "1 <<OK>>".to_owned()
                    }
                    Err(msg) => msg.to_owned(),
                }
            } else {
                "<<NotFound>>".to_owned()
            };
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ XY Array lists & bulk DATA_TO_XY ---
        if query == "<<GET_XY_LIST>>" {
            let list: Vec<String> = self.xy_arrays_num.keys().map(ToString::to_string).collect();
            self.write_122_destination(dst_raw, list.join("\n"), ctx)?;
            return Ok(true);
        }
        if query == "<<GET_XYN_LIST>>" {
            let list: Vec<&str> = self.xy_arrays_str.keys().map(String::as_str).collect();
            self.write_122_destination(dst_raw, list.join("\n"), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<DATA_TO_XY/") {
            let result = self.eval_122_data_to_xy(rest, query_ctx.scene.as_deref());
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Save cache, audio duration & wolfx existence ---
        if query == "<<DELETE_SAVE_CACHE>>" {
            let evicted = if let Some(cache) = query_ctx.save_read_cache.as_deref_mut() {
                let before = cache.len();
                cache.clear();
                before.saturating_sub(cache.len())
            } else {
                0
            };
            self.write_122_destination(dst_raw, evicted.to_string(), ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<LOAD_CHECK_WOLFX_FILE>>") {
            self.eval_122_load_check_wolfx(dst_raw, rest, ctx, save_store, assets)?;
            return Ok(true);
        }
        if let Some(raw_path) = query.strip_prefix("<<GET_SOUNDTIME>>") {
            let result = self.eval_122_get_soundtime(raw_path, assets);
            if result == "-1" {
                self.record_122_degraded_diag(query, &result);
            }
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        // --- WOLF 3.5+ Bounded pathfinding & costmap (`<<FIND_PATH_DIR>>`, `<<XY_FIND_PATH_DIR>>`, `<<XY_MAKE_COSTMAP_DIR>>`) ---
        if let Some(rest) = query.strip_prefix("<<FIND_PATH_DIR") {
            // Only claim structured `<<FIND_PATH_DIR.../SX=...>>` queries; malformed probes without
            // `SX=` fall through so unsupported-query diagnostics still fire cleanly when expected.
            if rest.contains("SX=") {
                let result = self.eval_122_find_path_dir(rest, ctx, query_ctx.scene.as_deref());
                self.maybe_record_122_degraded_diag(query, &result, false);
                self.write_122_destination(dst_raw, result, ctx)?;
                return Ok(true);
            }
        }
        if let Some(rest) = query.strip_prefix("<<XY_FIND_PATH_DIR") {
            let result = self.eval_122_xy_find_path_dir(rest);
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        if let Some(rest) = query.strip_prefix("<<XY_MAKE_COSTMAP_DIR") {
            let result = self.eval_122_xy_make_costmap_dir(rest);
            self.maybe_record_122_degraded_diag(query, &result, false);
            self.write_122_destination(dst_raw, result, ctx)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn eval_122_get_isnumber(&self, rest: &str) -> String {
        let (bank_kind, after_bank) = if let Some(r) = rest.strip_prefix("CDB") {
            (DatabaseKind::Mutable, r)
        } else if let Some(r) = rest.strip_prefix("SDB") {
            (DatabaseKind::System, r)
        } else if let Some(r) = rest.strip_prefix("UDB") {
            (DatabaseKind::User, r)
        } else {
            return "-1 <<Error>> Invalid DB".to_owned();
        };
        let header = after_bank.split(">>").next().unwrap_or(after_bank);
        let Some(t_idx) = header.find("/TYPE=") else {
            return "-1 <<Error>> Not found \"/TYPE=\"".to_owned();
        };
        let Some(i_idx) = header.find("/ITEM=") else {
            return "<<Error>> Not found \"/ITEM=\"".to_owned();
        };
        let type_id = parse_tag_int(&header[t_idx + "/TYPE=".len()..]).unwrap_or(-1);
        let item_id = parse_tag_int(&header[i_idx + "/ITEM=".len()..]).unwrap_or(-1);
        let Ok(t_u) = usize::try_from(type_id) else {
            return "-1 <<Error>> Type OOB".to_owned();
        };
        let Ok(i_u) = usize::try_from(item_id) else {
            return "-1 <<Error>> Item OOB".to_owned();
        };
        let Some(ty) = self
            .databases
            .tables
            .get(&bank_kind)
            .and_then(|list| list.get(t_u))
        else {
            return "-1 <<Error>> Type OOB".to_owned();
        };
        if i_u < ty.int_slots {
            "1".to_owned()
        } else if i_u < ty.int_slots + ty.str_slots {
            "0".to_owned()
        } else {
            "-1 <<Error>> Item OOB".to_owned()
        }
    }

    fn eval_122_get_typenum(&self, rest: &str) -> String {
        let bank_kind = if rest.starts_with("CDB") {
            DatabaseKind::Mutable
        } else if rest.starts_with("SDB") {
            DatabaseKind::System
        } else if rest.starts_with("UDB") {
            DatabaseKind::User
        } else {
            return "-1".to_owned();
        };
        self.databases
            .tables
            .get(&bank_kind)
            .map_or(0, Vec::len)
            .to_string()
    }

    fn record_122_degraded_diag(&mut self, query: &str, result: &str) {
        let preview = if query.chars().count() > 80 {
            let mut s: String = query.chars().take(77).collect();
            s.push_str("...");
            s
        } else {
            query.to_owned()
        };
        push_diagnostic_dedup(
            &mut self.pending_compat_diagnostics,
            Diagnostic::new(
                DiagnosticSeverity::Warning,
                "OP122_QUERY_DEGRADED",
                format!("op=122 0x40200 query {preview:?} degraded with result {result:?}"),
                Some("world/op122".to_owned()),
            ),
        );
    }

    fn maybe_record_122_degraded_diag(&mut self, query: &str, result: &str, flag_not_found: bool) {
        let degraded = result.starts_with("<<Error>>")
            || result.starts_with("<<ERROR>>")
            || result.starts_with("<<InvalidFileName>>")
            || result.starts_with("<InvalidFileName>")
            || result.starts_with("<<X_Y_Over>>")
            || result.starts_with("<<NoMap>>")
            || result.starts_with("<<NoXYarray>>")
            || result.starts_with("0 <<")
            || (flag_not_found && (result == "<<NotFound>>" || result == "<NotFound>"));
        if degraded {
            self.record_122_degraded_diag(query, result);
        }
    }

    fn eval_122_dir_exists(
        &mut self,
        dst_raw: i32,
        stripped: &str,
        ctx: VarContext,
        save_store: Option<&(dyn SaveStore + '_)>,
        assets: Option<&(dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        if stripped.starts_with("<<") || stripped.contains(['*', '?', '\u{1}']) {
            return Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("invalid directory-existence query path {stripped:?}"),
            });
        }
        let exists = if stripped.trim().is_empty() {
            false
        } else if let Ok(lower) = crate::host::normalize_virtual_dir_path(stripped)
            && !lower.is_empty()
        {
            let stripped_data = lower.strip_prefix("data/");
            let is_save_dir = save_store.is_some() && lower == "save";
            let is_virtual_dir = self.virtual_dirs.contains(&lower);
            let is_data_root =
                lower == "data" && assets.is_some_and(|host| !host.list_paths().is_empty());
            let prefix_a = format!("{lower}/");
            let prefix_b = stripped_data.map(|s| format!("{s}/"));
            let in_save_store = save_store.is_some_and(|store| {
                store.list_named().unwrap_or_default().iter().any(|raw| {
                    let norm = raw
                        .replace('\\', "/")
                        .trim_start_matches('/')
                        .to_ascii_lowercase();
                    norm.starts_with(&prefix_a)
                })
            });
            is_save_dir
                || is_virtual_dir
                || in_save_store
                || is_data_root
                || assets.is_some_and(|host| {
                    host.list_paths().iter().any(|raw| {
                        let norm = raw
                            .replace('\\', "/")
                            .trim_start_matches('/')
                            .to_ascii_lowercase();
                        norm.starts_with(&prefix_a)
                            || prefix_b.as_deref().is_some_and(|pb| norm.starts_with(pb))
                    })
                })
        } else {
            false
        };
        self.write_122_destination(
            dst_raw,
            if exists {
                "1".to_owned()
            } else {
                "0".to_owned()
            },
            ctx,
        )
    }

    /// WOLF 3.72+ `<<LOAD_CHECK_WOLFX_FILE>>` (`sub_A14BB0` `loc_A198E5` & official 3.739 manual):
    /// returns `<<NotProMode>>` whenever Pro encryption mode is not active; in Pro mode, appends
    /// `.wolfx` if omitted and verifies the target exists and can be read (`"1"`, `"<<Failed>>"`,
    /// or `"<<NotFound>>"`).
    fn eval_122_load_check_wolfx(
        &mut self,
        dst_raw: i32,
        stripped: &str,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        if stripped.starts_with("<<") || stripped.contains(['*', '?', '\u{1}']) {
            return Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("invalid wolfx check path {stripped:?}"),
            });
        }
        let is_pro = assets.as_deref().is_some_and(AssetHost::is_pro_mode);
        let result = if !is_pro {
            "<<NotProMode>>".to_owned()
        } else {
            let trimmed = stripped.trim();
            if trimmed.is_empty() {
                "<<NotFound>>".to_owned()
            } else {
                let with_ext = if trimmed.to_ascii_lowercase().ends_with(".wolfx") {
                    trimmed.to_owned()
                } else {
                    format!("{trimmed}.wolfx")
                };
                if let Ok(normalized) = normalize_virtual_save_path(&with_ext) {
                    let in_save = match save_store {
                        Some(store) => read_save_store_media(store, &normalized)?.is_some(),
                        None => false,
                    };
                    if in_save {
                        "1".to_owned()
                    } else if let Some(host) = assets
                        && let Some(candidate) = resolve_vfs_candidate(host, &normalized)
                    {
                        match host.read_bytes(&candidate) {
                            Ok(_) => "1".to_owned(),
                            Err(_) => "<<Failed>>".to_owned(),
                        }
                    } else {
                        "<<NotFound>>".to_owned()
                    }
                } else {
                    "<<NotFound>>".to_owned()
                }
            }
        };
        self.write_122_destination(dst_raw, result, ctx)
    }

    pub(super) fn eval_122_file_exists(
        &mut self,
        dst_raw: i32,
        stripped: &str,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&(dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        if stripped.starts_with("<<") || stripped.contains(['*', '?', '\u{1}']) {
            return Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("invalid file-existence query path {stripped:?}"),
            });
        }
        let exists = if stripped.trim().is_empty() {
            false
        } else if let Ok(normalized) = normalize_virtual_save_path(stripped) {
            let in_save = match save_store {
                Some(store) => read_save_store_media(store, &normalized)?.is_some(),
                None => false,
            };
            in_save
                || assets
                    .and_then(|host| resolve_vfs_candidate(host, &normalized))
                    .is_some()
        } else {
            false
        };
        self.write_122_destination(
            dst_raw,
            if exists {
                "1".to_owned()
            } else {
                "0".to_owned()
            },
            ctx,
        )
    }
}
