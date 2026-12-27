use super::regex::{wolf_regex_find_all_captures, wolf_regex_replace, wolf_regex_search};
use super::slice_hook::is_neutral_slice_text;
use super::text_utils::{
    normalize_virtual_save_path, reject_protected_write_path, replace_bounded,
    resolve_vfs_candidate, split_first_char, split_first_line, split_last_char,
    strip_wolf_special_codes, wolf_find_substring,
};
use super::vars::check_string_limit;
use super::{
    DatabaseValue, MAX_STRING_BYTES, SpecialQueryContext, VarContext, WorldError, WorldState,
};
use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, StringVarAddress, WolfInteger, decode_numeric_address,
    decode_string_address,
};
use crate::host::{AssetHost, ExecutionMode, SaveStore};
use wolf_data::{RawCommand, WolfString};

impl WorldState {
    /// Executes WOLF native opcode `122` (String Operation & Virtual File Read/Write/Exists).
    ///
    /// Matches GamePro `A0E170` flag layout:
    /// - `args[0]`: destination variable address (string variable or numeric variable for atoi)
    /// - `args[1]`: packed flags:
    ///   - `op = flags & 0x0F00`:
    ///     - `0x000`: set (`=`)
    ///     - `0x100`: append (`+=`)
    ///     - `0x200`: extract first line (non-destructive)
    ///     - `0x300`: consume first line from source string variable
    ///     - `0x400`: consume first UTF-8 character from source string variable
    ///     - `0x500`: read virtual file via [`SaveStore`] with fallback to read-only [`AssetHost`]
    ///       (auto-detecting UTF-8/Shift-JIS/GBK/Big5 and stripping CR; `"<NoFile>"` if missing),
    ///       or `<<GET_FILE_EXIST>>` query against [`SaveStore`] and [`AssetHost`]
    ///     - `0x600`: write virtual file via [`SaveStore`] (rejecting `BasicData/*.dat`/`.project`)
    ///     - `0x700`: list directory entries via [`AssetHost`]
    ///     - `0x800`: remove all occurrences of `pattern` (restarting scan from index 0)
    ///     - `0x900`: replace all occurrences of `pattern` with `replacement`
    ///     - `0xA00`: slice before delimiter (writes `"<<NotFound>>"` if absent)
    ///     - `0xB00`: slice after delimiter (writes `"<<NotFound>>"` if absent)
    ///   - `source_mode = flags & 0x0F`: `0` literal (`strings[0]`), `1` variable (`args[2]`),
    ///     `2` numeric-to-string (`args[2]`)
    ///   - `flags & 0x40200 == 0x40200`: special `<<GET_FILE_EXIST>>` check against [`SaveStore`]
    ///     and [`AssetHost`]
    pub fn execute_string_command(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
    ) -> Result<(), WorldError> {
        self.execute_string_command_with_assets(cmd, ctx, save_store, None)
    }

    /// Executes WOLF native opcode `122` with optional [`AssetHost`] for read-only VFS reads
    /// (`0x500`), `<<GET_FILE_EXIST>>` queries (`0x500`/`0x40200`), and directory listing (`0x700`).
    pub fn execute_string_command_with_assets(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        self.execute_string_command_with_context(
            cmd,
            ctx,
            save_store,
            assets,
            SpecialQueryContext::default(),
        )
    }

    /// Executes WOLF native opcode `122` with full subsystem context (`PictureManager`, `MapScene`,
    /// `SaveReadCache`) for WOLF 3.5+ `0x40200` / `0x500` special queries.
    pub fn execute_string_command_with_context(
        &mut self,
        cmd: &RawCommand,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
        assets: Option<&mut (dyn AssetHost + '_)>,
        mut query_ctx: SpecialQueryContext<'_>,
    ) -> Result<(), WorldError> {
        if cmd.opcode != 122 || cmd.args.len() < 2 {
            return Err(WorldError::InvalidCommand {
                opcode: cmd.opcode,
                reason: format!("expected at least 2 args for 122, got {}", cmd.args.len()),
            });
        }
        let flags = cmd.args[1] as u32;
        let dst_raw = if (flags & 0x10) != 0 {
            self.resolve_operand(cmd.args[0], ctx)?
        } else {
            cmd.args[0]
        };
        let op = flags & 0x0F00;
        let source_mode = flags & 0x0F;

        // Keyboard text input (`source_mode == 3`, IDA `A11379..A071DB`):
        if source_mode == 3 {
            return self.execute_122_keyboard_input(cmd, flags, dst_raw, ctx);
        }

        // WOLF 3.x extended string-op bank (`flags & 0x40000 != 0`, GamePro `0x9fe159..0x9ffa20`
        // & WOLF 3.72 `sub_9F6850`):
        // Must dispatch BEFORE standard `0x500` (file read) / `0x600` (file write) so `0x40500`
        // (regex find-all) and `0x40600` (regex capture group 1) are never misrouted to file I/O.
        if (flags & 0x40000) != 0 {
            return self.execute_122_extended(
                cmd,
                flags,
                dst_raw,
                ctx,
                save_store,
                assets,
                &mut query_ctx,
            );
        }

        match op {
            0x500 => self.execute_122_file_read(
                cmd,
                source_mode,
                dst_raw,
                ctx,
                save_store,
                assets,
                &mut query_ctx,
            ),
            0x600 => self.execute_122_file_write(cmd, source_mode, dst_raw, ctx, save_store),
            0x700 => self.execute_122_dir_list(
                cmd,
                source_mode,
                dst_raw,
                ctx,
                save_store.as_deref(),
                assets,
            ),
            _ => self.execute_122_standard(cmd, flags, dst_raw, ctx),
        }
    }

    fn execute_122_keyboard_input(
        &mut self,
        cmd: &RawCommand,
        flags: u32,
        dst_raw: i32,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        // In non-interactive / headless contexts, preserve prefilled text (`0x2000`) clamped to
        // `args[2]` (`4..=5000`) and set `Sys[39] = 0` (accepted), or write `""` and set
        // `Sys[39] = -1` (cancelable `0x1000`) / `0` (non-cancelable).
        let limit = cmd
            .args
            .get(2)
            .map(|&a| self.resolve_operand(a, ctx))
            .transpose()?
            .unwrap_or(16)
            .clamp(4, 5000) as usize;
        let prefill = (flags & 0x2000) != 0;
        let can_cancel = (flags & 0x1000) != 0;
        if prefill {
            let existing = self.read_122_destination_text(dst_raw, ctx)?;
            let trimmed: String = existing.chars().take(limit).collect();
            self.write_122_destination(dst_raw, trimmed, ctx)?;
            self.systems.set_number(39, 0);
        } else {
            self.write_122_destination(dst_raw, String::new(), ctx)?;
            self.systems.set_number(39, if can_cancel { -1 } else { 0 });
        }
        Ok(())
    }

    fn execute_122_extended(
        &mut self,
        cmd: &RawCommand,
        flags: u32,
        dst_raw: i32,
        ctx: VarContext,
        mut save_store: Option<&mut (dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
        query_ctx: &mut SpecialQueryContext<'_>,
    ) -> Result<(), WorldError> {
        let op = flags & 0x0F00;
        let source_mode = flags & 0x0F;
        match op {
            0x000 => {
                // Strip special WOLF rich-text control codes (`0x40000`/`0x40001`/`0x40002`,
                // WOLF 3.72 `sub_9F6850` -> `sub_424440` + `sub_93F4B0` on `ver >= 356`, #45).
                let src_translated = self.is_122_source_translated(cmd, source_mode, 0, 2, ctx);
                let src_text = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let escape_backslashes = self.effective_behavior_version() >= 356;
                let stripped = strip_wolf_special_codes(&src_text, escape_backslashes);
                check_string_limit(&stripped)?;
                self.write_122_destination(dst_raw, stripped, ctx)?;
                if src_translated
                    && let Ok(dst_var) = decode_string_address(dst_raw, ctx.common_event)
                {
                    self.translated_string_vars.insert(dst_var);
                }
                Ok(())
            }
            0x100 => {
                // Consume last 1 UTF-8 character (`0x40100`/`0x40101`/`0x40102`,
                // GamePro `0x9fe61f..0x9fe806`: `に↓から最後1文字切り出し(+↓文ｶｯﾄ)`):
                // writes the trailing character into `dst_raw`, and when the source is a
                // consumable string variable (`source_mode == 1` or indirect `2`), writes the
                // remaining prefix back into `src_var`.
                let (src_text, src_var) = self.read_122_consumable_source(cmd, source_mode, ctx)?;
                let src_translated = match src_var {
                    Some(var) => self.translated_string_vars.contains(&var),
                    None => self.is_122_source_translated(cmd, source_mode, 0, 2, ctx),
                };
                let (prefix, last) = split_last_char(&src_text);
                let prefix = prefix.to_owned();
                let last = last.to_owned();
                if let Some(var) = src_var {
                    self.write_string_with_ctx(var, prefix, ctx)?;
                    self.active_slice_vars.insert(var);
                    if src_translated {
                        self.translated_string_vars.insert(var);
                    }
                }
                self.write_122_destination(dst_raw, last, ctx)?;
                if src_translated
                    && let Ok(dst_var) = decode_string_address(dst_raw, ctx.common_event)
                {
                    self.translated_string_vars.insert(dst_var);
                }
                Ok(())
            }
            0x200 => {
                // WOLF 2.x/3.5+ Special Query (`0x40200`, IDA `kalwud_372` `sub_A14BB0`).
                let query = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                if self.eval_122_special_query(
                    dst_raw,
                    &query,
                    ctx,
                    save_store.as_deref_mut(),
                    assets.as_deref_mut(),
                    query_ctx,
                )? {
                    return Ok(());
                }
                if query.starts_with("<<") {
                    return Err(WorldError::InvalidCommand {
                        opcode: 122,
                        reason: format!("unsupported 122 special text query {query:?}"),
                    });
                }
                self.eval_122_file_exists(dst_raw, &query, ctx, save_store, assets.as_deref())
            }
            0x300 => {
                // Custom-delimiter split-cut (`0x40300`/`0x40301`/`0x40302`, IDA `kalwud_exe/Game.exe`
                // `sub_9F6850` `0x9f9870..0x9f99f8` & `LABEL_587` `0x9fab75..0x9fabe5`):
                // Splits source at first occurrence of delimiter (`strings[1]` / `args[3]`):
                // writes head to `dst_raw` and (when `source_mode == 1`) writes tail back into
                // the source string variable. When delimiter is absent or empty, leaves `src_var`
                // untouched and writes `"<<NotFound>>"` to `dst_raw` (fixes `Itsuka Mita Yume`
                // `CE#941` & `RIMWING` `CE#92` infinite loops!).
                let (src_text, src_var) = self.read_122_consumable_source(cmd, source_mode, ctx)?;
                let src_translated = match src_var {
                    Some(var) => self.translated_string_vars.contains(&var),
                    None => self.is_122_source_translated(cmd, source_mode, 0, 2, ctx),
                };
                let delim_mode = (flags >> 4) & 0x0F;
                let delim = self.resolve_122_source(cmd, delim_mode, 1, 3, ctx)?;
                if !delim.is_empty()
                    && let Some(pos) = wolf_find_substring(&src_text, &delim)
                {
                    let head = src_text[..pos].to_owned();
                    let tail = src_text[pos + delim.len()..].to_owned();
                    if let Some(var) = src_var {
                        self.write_string_with_ctx(var, tail, ctx)?;
                        self.active_slice_vars.insert(var);
                        if src_translated {
                            self.translated_string_vars.insert(var);
                        }
                    }
                    self.write_122_destination(dst_raw, head, ctx)?;
                    if src_translated
                        && let Ok(dst_var) = decode_string_address(dst_raw, ctx.common_event)
                    {
                        self.translated_string_vars.insert(dst_var);
                    }
                    return Ok(());
                }
                self.write_122_destination(dst_raw, "<<NotFound>>".to_owned(), ctx)
            }
            0x400 => {
                // Regex replace (`0x40400`, GamePro `0x9ff6eb..0x9ff870`):
                // Replaces all regex matches of `pattern` with `replacement` (`$&`/`$0`/`$1..$9`/`$$`)
                // on destination text, then expands variable tokens (`0x9ff845`).
                let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let rep_mode = (flags >> 4) & 0x0F;
                let replacement = self.resolve_122_source(cmd, rep_mode, 1, 3, ctx)?;
                let current = self.read_122_destination_text(dst_raw, ctx)?;
                let replaced = wolf_regex_replace(&current, &pattern, &replacement)?;
                let expanded = self.expand_text(&replaced, ctx)?;
                self.write_122_destination(dst_raw, expanded, ctx)
            }
            0x500 => {
                // Regex extract all capture groups (`0x40500`, IDA `kalwud_372` `sub_9F6850`
                // `0x9f9e39..0x9fa3f8`): runs up to 1000 non-overlapping searches, collects
                // capture groups `1..smatch.size()` (up to 100 total entries), joins with
                // `"\n"`, then expands variable tokens (`sub_937D70`).
                let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let current = self.read_122_destination_text(dst_raw, ctx)?;
                let captures = wolf_regex_find_all_captures(&current, &pattern, 1000, 100);
                let joined = captures.join("\n");
                check_string_limit(&joined)?;
                let expanded = self.expand_text(&joined, ctx)?;
                self.write_122_destination(dst_raw, expanded, ctx)
            }
            0x600 => {
                // Regex search capture group 1 (`0x40600`, IDA `kalwud_372` `sub_9F6850`
                // `0x9f9add..0x9f9cda`): extracts capture group 1 from first match (or `""`),
                // then expands variable tokens (`sub_937D70`).
                let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let current = self.read_122_destination_text(dst_raw, ctx)?;
                let captured = wolf_regex_search(&current, &pattern)
                    .and_then(|m| m.group(&current, 1).map(str::to_owned))
                    .unwrap_or_default();
                let expanded = self.expand_text(&captured, ctx)?;
                self.write_122_destination(dst_raw, expanded, ctx)
            }
            other => Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("unsupported extended 122 string operation 0x4{other:04x}"),
            }),
        }
    }

    fn execute_122_file_read(
        &mut self,
        cmd: &RawCommand,
        source_mode: u32,
        dst_raw: i32,
        ctx: VarContext,
        mut save_store: Option<&mut (dyn SaveStore + '_)>,
        mut assets: Option<&mut (dyn AssetHost + '_)>,
        query_ctx: &mut SpecialQueryContext<'_>,
    ) -> Result<(), WorldError> {
        // `0x500` handles `<<GET_FILE_EXIST>>` / `<<GET_DIRECTORY_EXIST>>` / `<<GET_MAPEV_FILENAME>>`
        // queries (WOLF 2.x/3.x `flags = 0x500/0x501`) as well as text reads from `SaveStore` first,
        // falling back to read-only `AssetHost` (VFS, stripping an optional leading `Data/` prefix)
        // with legacy CJK auto-decoding and CR stripping (`94FE82..94FEC3`).
        let path = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
        if path.starts_with("<<") {
            if self.eval_122_special_query(
                dst_raw,
                &path,
                ctx,
                save_store.as_deref_mut(),
                assets.as_deref_mut(),
                query_ctx,
            )? {
                return Ok(());
            }
            return Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("unsupported 122 special text query {path:?}"),
            });
        }
        // Native `Game.exe` (`sub_459540`, `0x45a794..0x45a96a`): only rejects paths with `:`
        // or `..`; an empty filename or a safe relative directory path ending in `/` or `\`
        // (e.g. `"\sysS[52]\cself[8]"` expanding to `"Data/"` when `\cself[8]` is empty) fails
        // `FileOpen` cleanly and yields `"<NoFile>"`.
        let trimmed_path = path.trim();
        if trimmed_path.is_empty()
            || (trimmed_path.ends_with(['/', '\\'])
                && crate::host::normalize_virtual_dir_path(trimmed_path).is_ok())
        {
            return self.write_122_destination(dst_raw, "<NoFile>".to_owned(), ctx);
        }
        let normalized = normalize_virtual_save_path(&path)?;
        if save_store.is_none() && assets.is_none() {
            return Err(WorldError::MissingSaveStore(format!("read {normalized}")));
        }
        let bytes = if let Some(store) = save_store
            && let Some(saved_bytes) = store.read_named(&normalized)?
        {
            Some(saved_bytes)
        } else if let Some(host) = assets
            && let Some(candidate) = resolve_vfs_candidate(host, &normalized)
        {
            Some(host.read_bytes(&candidate)?)
        } else {
            None
        };
        let encoding = match cmd
            .args
            .get(3)
            .map(|&a| self.resolve_operand(a, ctx))
            .transpose()?
            .unwrap_or(0)
        {
            1 => wolf_data::TextEncoding::Utf8,
            2 => wolf_data::TextEncoding::Cp932,
            _ => wolf_data::TextEncoding::Auto,
        };
        let content = match bytes {
            Some(raw) => {
                let decoded = wolf_data::decode_text_document(&raw, encoding).0;
                let cleaned = decoded
                    .strip_prefix('\u{feff}')
                    .unwrap_or(&decoded)
                    .replace('\r', "");
                // Native `Game.exe` `sub_4596F0` (`0x45ac84 -> LABEL_194 -> 0x45bb72`):
                // `op=122 0x500` file reads pass through `sub_4262D0` (`expand_text`) before
                // storing into `dst` so embedded `\udb[...]` / `\v[...]` references resolve
                // consistently with literal strings.
                self.expand_text(&cleaned, ctx)?
            }
            None => "<NoFile>".to_owned(),
        };
        check_string_limit(&content)?;
        self.write_122_destination(dst_raw, content, ctx)
    }

    fn execute_122_file_write(
        &mut self,
        cmd: &RawCommand,
        source_mode: u32,
        dst_raw: i32,
        ctx: VarContext,
        save_store: Option<&mut (dyn SaveStore + '_)>,
    ) -> Result<(), WorldError> {
        let path = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
        if path.trim().is_empty() {
            return Ok(());
        }
        let normalized = normalize_virtual_save_path(&path)?;
        reject_protected_write_path(&normalized)?;
        let payload = if let Ok(str_addr) = decode_string_address(dst_raw, ctx.common_event) {
            self.read_string_with_ctx(str_addr, ctx)?
        } else {
            self.resolve_operand(dst_raw, ctx)?.to_string()
        };
        // GamePro.exe `0x9fd6c8..0x9fd7bd`: optional 4th arg `args[3]` selects output text
        // encoding (`0` = UTF-8 without BOM, `1` = UTF-8 with BOM `EF BB BF`, `2` = Shift-JIS/CP932, #101).
        let encoding_code = cmd
            .args
            .get(3)
            .map(|&a| self.resolve_operand(a, ctx))
            .transpose()?
            .unwrap_or(0);
        let store = save_store
            .ok_or_else(|| WorldError::MissingSaveStore(format!("write {normalized}")))?;
        if encoding_code == 1 && !payload.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]) {
            let mut with_bom = Vec::with_capacity(3 + payload.len());
            with_bom.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            with_bom.extend_from_slice(payload.as_bytes());
            store.write_named(&normalized, &with_bom)?;
        } else if encoding_code == 2 {
            let cp932 = wolf_data::encode_cp932(&payload);
            store.write_named(&normalized, &cp932)?;
        } else {
            store.write_named(&normalized, payload.as_bytes())?;
        }
        Ok(())
    }

    fn execute_122_dir_list(
        &mut self,
        cmd: &RawCommand,
        source_mode: u32,
        dst_raw: i32,
        ctx: VarContext,
        save_store: Option<&dyn SaveStore>,
        assets: Option<&mut (dyn AssetHost + '_)>,
    ) -> Result<(), WorldError> {
        let folder = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
        let norm_folder = crate::host::normalize_virtual_dir_path(&folder)
            .map_err(|_| WorldError::ProtectedPath(folder.clone()))?;
        let stripped_data = norm_folder
            .strip_prefix("data/")
            .or_else(|| (norm_folder == "data").then_some(""))
            .unwrap_or(&norm_folder);
        let mut matched: Vec<String> = Vec::new();
        let mut seen_lower: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut push_path = |raw_path: &str| {
            let norm_path = raw_path.replace('\\', "/");
            let lower = norm_path.to_ascii_lowercase();
            let rel = if stripped_data.is_empty() {
                Some(norm_path.as_str())
            } else if let Some(rest) = lower.strip_prefix(&format!("{stripped_data}/")) {
                Some(&norm_path[norm_path.len() - rest.len()..])
            } else {
                lower
                    .strip_prefix(&format!("{norm_folder}/"))
                    .map(|rest| &norm_path[norm_path.len() - rest.len()..])
            };
            if let Some(name) = rel
                && !name.is_empty()
                && !name.contains('/')
                && seen_lower.insert(name.to_ascii_lowercase())
            {
                matched.push(name.to_owned());
            }
        };
        // Include runtime SaveStore slots (`Save/SaveDataNN.sav` in canonical WOLF PascalCase so
        // case-sensitive save UIs like `If folder_list contains "SaveData01"` find newly saved
        // slots) and named save blobs before static VFS assets.
        if let Some(store) = save_store {
            if let Ok(slots) = store.list_slots() {
                for slot in slots {
                    let canonical = crate::save::SaveSlotRef::Numbered(slot).canonical_path();
                    push_path(&canonical);
                }
            }
            if let Ok(named) = store.list_named() {
                for key in named {
                    push_path(&key);
                }
            }
        }
        if let Some(host) = assets {
            for raw_path in host.list_paths() {
                push_path(&raw_path);
            }
        }
        matched.sort();
        matched.dedup();
        let joined = matched.join("\n");
        check_string_limit(&joined)?;
        self.write_122_destination(dst_raw, joined, ctx)
    }

    fn execute_122_standard(
        &mut self,
        cmd: &RawCommand,
        flags: u32,
        dst_raw: i32,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        let op = flags & 0x0F00;
        let source_mode = flags & 0x0F;
        match op {
            0x000 => {
                // Set (propagate pre-slice translated marker across direct, indirect, and
                // literal-expanded translated string variable copies).
                let src_translated = self.is_122_source_translated(cmd, source_mode, 0, 2, ctx);
                let val = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                self.write_122_destination(dst_raw, val, ctx)?;
                if src_translated
                    && let Ok(dst_var) = decode_string_address(dst_raw, ctx.common_event)
                {
                    self.translated_string_vars.insert(dst_var);
                }
                Ok(())
            }
            0x100 => {
                // Append (preserve/propagate translated marker when appending translated content
                // onto a neutral/empty or already-translated variable, or neutral whitespace/
                // punctuation/controls onto an already-translated variable; clear on mixed text).
                let dst_var = decode_string_address(dst_raw, ctx.common_event).ok();
                let dst_was_translated =
                    dst_var.is_some_and(|var| self.translated_string_vars.contains(&var));
                let rhs_translated = self.is_122_source_translated(cmd, source_mode, 0, 2, ctx);
                let rhs = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let mut current = self.read_122_destination_text(dst_raw, ctx)?;
                if current.len().saturating_add(rhs.len()) > MAX_STRING_BYTES {
                    return Err(WorldError::StringLimit {
                        limit: MAX_STRING_BYTES,
                    });
                }
                let keep_translated = (is_neutral_slice_text(&current) && rhs_translated)
                    || (dst_was_translated && (rhs_translated || is_neutral_slice_text(&rhs)));
                current.push_str(&rhs);
                self.write_122_destination(dst_raw, current, ctx)?;
                if keep_translated && let Some(var) = dst_var {
                    self.translated_string_vars.insert(var);
                }
                Ok(())
            }
            0x200 => self.execute_122_peek_first_line(cmd, source_mode, dst_raw, ctx),
            0x300 => self.execute_122_consume_slice(cmd, source_mode, dst_raw, ctx, true),
            0x400 => self.execute_122_consume_slice(cmd, source_mode, dst_raw, ctx, false),
            0x800 => {
                // Remove all occurrences (restarting from 0 so newly formed matches also collapse)
                let dst_var = decode_string_address(dst_raw, ctx.common_event).ok();
                let was_translated =
                    dst_var.is_some_and(|var| self.translated_string_vars.contains(&var));
                let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let mut current = self.read_122_destination_text(dst_raw, ctx)?;
                if !pattern.is_empty() {
                    while let Some(pos) = wolf_find_substring(&current, &pattern) {
                        current.replace_range(pos..pos + pattern.len(), "");
                    }
                }
                self.write_122_destination(dst_raw, current, ctx)?;
                if was_translated && let Some(var) = dst_var {
                    self.translated_string_vars.insert(var);
                }
                Ok(())
            }
            0x900 => {
                // Replace all occurrences of pattern (`strings[0]`/`args[2]`) with replacement (`strings[1]`/`args[3]`)
                let dst_var = decode_string_address(dst_raw, ctx.common_event).ok();
                let was_translated =
                    dst_var.is_some_and(|var| self.translated_string_vars.contains(&var));
                let pattern = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let rep_mode = (flags >> 4) & 0x0F;
                let rep_translated = self.is_122_source_translated(cmd, rep_mode, 1, 3, ctx);
                let replacement = self.resolve_122_source(cmd, rep_mode, 1, 3, ctx)?;
                let current = self.read_122_destination_text(dst_raw, ctx)?;
                let replaced = if pattern.is_empty() {
                    current
                } else {
                    replace_bounded(&current, &pattern, &replacement)?
                };
                self.write_122_destination(dst_raw, replaced, ctx)?;
                if was_translated
                    && (rep_translated || is_neutral_slice_text(&replacement))
                    && let Some(var) = dst_var
                {
                    self.translated_string_vars.insert(var);
                }
                Ok(())
            }
            0xA00 | 0xB00 => {
                // Slice before (`0xA00`) or after (`0xB00`) delimiter; `<<NotFound>>` if absent.
                // Preserve active/translated slice tracking across in-place delimiter trims
                // (such as skipping past `\w[20]` inside an active typewriter line).
                let dst_var = decode_string_address(dst_raw, ctx.common_event).ok();
                let was_sliced = dst_var.is_some_and(|var| self.active_slice_vars.contains(&var));
                let was_translated =
                    dst_var.is_some_and(|var| self.translated_string_vars.contains(&var));
                let delim = self.resolve_122_source(cmd, source_mode, 0, 2, ctx)?;
                let current = self.read_122_destination_text(dst_raw, ctx)?;
                let sliced = if delim.is_empty() {
                    "<<NotFound>>".to_owned()
                } else if let Some(pos) = wolf_find_substring(&current, &delim) {
                    if op == 0xA00 {
                        current[..pos].to_owned()
                    } else {
                        current[pos + delim.len()..].to_owned()
                    }
                } else {
                    "<<NotFound>>".to_owned()
                };
                self.write_122_destination(dst_raw, sliced, ctx)?;
                if let Some(var) = dst_var {
                    if was_sliced {
                        self.active_slice_vars.insert(var);
                    }
                    if was_translated {
                        self.translated_string_vars.insert(var);
                    }
                }
                Ok(())
            }
            other => Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("unsupported 122 string operation {other:#x}"),
            }),
        }
    }

    /// Writes a fallback string into a `122` destination variable during Compat-mode recovery.
    pub fn write_122_destination_compat(
        &mut self,
        dst_raw: i32,
        value: String,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        self.write_122_destination(dst_raw, value, ctx)
    }

    /// Helper for `op=122` interactive text input (`Vm` reads prefill/backup before entering wait).
    pub fn read_122_destination_text_public(
        &self,
        dst_raw: i32,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        self.read_122_destination_text(dst_raw, ctx)
    }

    /// Resolves the primary source text of an `op=122` command for Compat-mode unknown-query echo.
    pub fn resolve_122_source_preview(&self, cmd: &RawCommand, ctx: VarContext) -> Option<String> {
        let flags = (*cmd.args.get(1)?) as u32;
        let source_mode = flags & 0x0F;
        self.resolve_122_source(cmd, source_mode, 0, 2, ctx).ok()
    }

    fn resolve_122_source(
        &self,
        cmd: &RawCommand,
        mode: u32,
        str_idx: usize,
        arg_idx: usize,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        match mode {
            0 => {
                let raw = cmd.strings.get(str_idx).map_or("", WolfString::as_str);
                self.expand_text(raw, ctx)
            }
            1 => {
                // IDA-verified `Drago Noka/Game.exe` `0x4602a2..0x4602c7` & `GamePro.exe`
                // `0xa2fe0c..0xa2fff9`: `op=122` source mode `1` (variable reference) copies
                // raw variable text WITHOUT running `94FC50` `expand_text` (only mode `0`
                // string literals expand).
                let raw_addr =
                    *cmd.args
                        .get(arg_idx)
                        .ok_or_else(|| WorldError::InvalidCommand {
                            opcode: 122,
                            reason: format!("missing 122 source address at args[{arg_idx}]"),
                        })?;
                self.read_encoded_as_text(raw_addr, ctx)
            }
            2 => {
                // IDA-verified `Thicc Rogue.exe` `0x45632e..0x47060b`: `op=122` source mode `2`
                // ("read string variable by variable-ID expression", WITHOUT `\v`/`\s` expansion).
                // 1) Resolve the operand `raw_val` to the target variable ID `ptr`.
                let raw_val = *cmd
                    .args
                    .get(arg_idx)
                    .ok_or_else(|| WorldError::InvalidCommand {
                        opcode: 122,
                        reason: format!("missing 122 indirect/numeric source at args[{arg_idx}]"),
                    })?;
                let ptr = self.resolve_122_mode2_ptr(raw_val, ctx);
                // 2) Dereference `ptr` strictly as a STRING variable without expansion.
                // Native WOLF yields `"<<ERROR>>"` for `< 1_000_000`, INT DB fields, OOB DB
                // cells, or any non-string variable address (used by scripts like `CE#219`
                // bubble sort to distinguish INT vs STR database columns).
                if ptr < 1_000_000 {
                    Ok("<<ERROR>>".to_owned())
                } else if let Some(db_addr) = DatabaseAddress::decode(ptr) {
                    match self.databases.read_value(db_addr) {
                        Ok(DatabaseValue::Text(text)) => Ok(text),
                        _ => Ok("<<ERROR>>".to_owned()),
                    }
                } else if let Ok(str_addr) = decode_string_address(ptr, ctx.common_event) {
                    match self.read_string_with_ctx(str_addr, ctx) {
                        Ok(text) => Ok(text),
                        Err(_) => Ok("<<ERROR>>".to_owned()),
                    }
                } else {
                    Ok("<<ERROR>>".to_owned())
                }
            }
            other => Err(WorldError::InvalidCommand {
                opcode: 122,
                reason: format!("unsupported 122 source mode {other}"),
            }),
        }
    }

    /// Executes `op=122` `0x200` (non-destructive first-line peek), pre-translating multi-line
    /// dialogue read-only while respecting `active_slice_vars` so peek + `0x300` consume loops
    /// stay consistent on unmatched multi-line suffixes.
    fn execute_122_peek_first_line(
        &mut self,
        cmd: &RawCommand,
        source_mode: u32,
        dst_raw: i32,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        let (mut src, src_var) = self.read_122_consumable_source(cmd, source_mode, ctx)?;
        let mut src_translated = match src_var {
            Some(var) => self.translated_string_vars.contains(&var),
            None => self.is_122_source_translated(cmd, source_mode, 0, 2, ctx),
        };
        let already_slicing = src_var.is_some_and(|var| self.active_slice_vars.contains(&var));
        if !src_translated
            && !already_slicing
            && let Some(translated) = self.try_translate_slice_source(&src, true)
        {
            src = translated;
            src_translated = true;
        }
        let (line, _) = split_first_line(&src);
        self.write_122_destination(dst_raw, line.to_owned(), ctx)?;
        if src_translated && let Ok(dst_var) = decode_string_address(dst_raw, ctx.common_event) {
            self.translated_string_vars.insert(dst_var);
        }
        Ok(())
    }

    /// Executes `op=122` `0x300` (consume first line) or `0x400` (consume first UTF-8 char),
    /// applying conservative pre-slice `TextHook` translation across all source forms (direct
    /// string var, indirect var pointer, literal, and read-only DB cell) while never mutating
    /// databases or corrupting DB keys, paths, or structured data lists.
    fn execute_122_consume_slice(
        &mut self,
        cmd: &RawCommand,
        source_mode: u32,
        dst_raw: i32,
        ctx: VarContext,
        line_mode: bool,
    ) -> Result<(), WorldError> {
        let (mut src_text, src_var) = self.read_122_consumable_source(cmd, source_mode, ctx)?;
        let mut src_is_translated = match src_var {
            Some(var) => self.translated_string_vars.contains(&var),
            None => self.is_122_source_translated(cmd, source_mode, 0, 2, ctx),
        };
        let already_slicing = src_var.is_some_and(|var| self.active_slice_vars.contains(&var));
        if !src_is_translated
            && !already_slicing
            && let Some(translated) = self.try_translate_slice_source(&src_text, line_mode)
        {
            src_text = translated;
            src_is_translated = true;
        }
        let (head, rest) = if line_mode {
            split_first_line(&src_text)
        } else {
            split_first_char(&src_text)
        };
        let head = head.to_owned();
        let rest = rest.to_owned();
        if let Some(var) = src_var {
            self.write_string_with_ctx(var, rest, ctx)?;
            self.active_slice_vars.insert(var);
            if src_is_translated {
                self.translated_string_vars.insert(var);
            }
        }
        self.write_122_destination(dst_raw, head, ctx)?;
        if src_is_translated && let Ok(dst_var) = decode_string_address(dst_raw, ctx.common_event) {
            self.translated_string_vars.insert(dst_var);
        }
        Ok(())
    }

    fn try_translate_slice_source(&self, text: &str, require_multiline: bool) -> Option<String> {
        let hook = self.text_hook.as_deref().filter(|h| h.is_active())?;
        hook.resolve_slice_text(text, require_multiline)
    }

    fn read_122_consumable_source(
        &self,
        cmd: &RawCommand,
        mode: u32,
        ctx: VarContext,
    ) -> Result<(String, Option<StringVarAddress>), WorldError> {
        match mode {
            1 => {
                let raw_addr = *cmd.args.get(2).ok_or_else(|| WorldError::InvalidCommand {
                    opcode: 122,
                    reason: "missing 122 consumable source address at args[2]".into(),
                })?;
                if let Ok(str_addr) = decode_string_address(raw_addr, ctx.common_event) {
                    return Ok((self.read_string_with_ctx(str_addr, ctx)?, Some(str_addr)));
                }
            }
            2 => {
                let raw_val = *cmd.args.get(2).ok_or_else(|| WorldError::InvalidCommand {
                    opcode: 122,
                    reason: "missing 122 indirect/numeric source at args[2]".into(),
                })?;
                let ptr = self.resolve_122_mode2_ptr(raw_val, ctx);
                if ptr >= 1_000_000
                    && let Ok(str_addr) = decode_string_address(ptr, ctx.common_event)
                {
                    return Ok((self.read_string_with_ctx(str_addr, ctx)?, Some(str_addr)));
                }
            }
            _ => {}
        }
        Ok((self.resolve_122_source(cmd, mode, 0, 2, ctx)?, None))
    }

    fn read_122_destination_text(
        &self,
        dst_raw: i32,
        ctx: VarContext,
    ) -> Result<String, WorldError> {
        if let Some(db_addr) = DatabaseAddress::decode(dst_raw) {
            Ok(self.databases.read_value(db_addr)?.into_text())
        } else {
            match decode_string_address(dst_raw, ctx.common_event) {
                Ok(str_addr) => self.read_string_with_ctx(str_addr, ctx),
                Err(ArithmeticError::MissingCommonContext(_))
                    if self.execution_mode == ExecutionMode::Compat =>
                {
                    Ok(String::new())
                }
                Err(_) => match decode_numeric_address(dst_raw, ctx.common_event) {
                    Ok(addr) => Ok(self.read_number(addr, ctx)?.to_string()),
                    Err(
                        ArithmeticError::MissingCommonContext(_)
                        | ArithmeticError::InvalidAddress(_),
                    ) if self.execution_mode == ExecutionMode::Compat => Ok("0".to_owned()),
                    Err(err) => Err(err.into()),
                },
            }
        }
    }

    pub(super) fn write_122_destination(
        &mut self,
        dst_raw: i32,
        value: String,
        ctx: VarContext,
    ) -> Result<(), WorldError> {
        if let Some(db_addr) = DatabaseAddress::decode(dst_raw) {
            // Native `GamePro.exe 3.735` (`0x9eee1f..0x9eee5d`): `op=122` allows transient in-memory
            // writes across Mutable, User, and System databases, degrading OOB/type errors in Compat.
            let write_res = (|| -> Result<(), WorldError> {
                let target_val = match self.databases.value_before_mutable_write(db_addr)? {
                    DatabaseValue::Text(_) => DatabaseValue::Text(value),
                    DatabaseValue::Number(_) => {
                        DatabaseValue::Number(WolfInteger::parse_native_integer(&value)?)
                    }
                };
                self.databases.write_mutable(db_addr, target_val)
            })();
            match write_res {
                Ok(()) => Ok(()),
                Err(err)
                    if self.execution_mode == ExecutionMode::Compat
                        && super::database_mutate::is_db_oob_error(&err) =>
                {
                    crate::host::push_diagnostic_dedup(
                        &mut self.pending_compat_diagnostics,
                        crate::host::Diagnostic::new(
                            crate::host::DiagnosticSeverity::Warning,
                            "DB_122_WRITE_DEGRADED",
                            format!(
                                "op=122 DB write to {db_addr:?} degraded in compat mode: {err}"
                            ),
                            None,
                        ),
                    );
                    Ok(())
                }
                Err(err) => Err(err),
            }
        } else {
            match decode_string_address(dst_raw, ctx.common_event) {
                Ok(str_addr) => self.write_string_with_ctx(str_addr, value, ctx),
                Err(ArithmeticError::MissingCommonContext(_))
                    if self.execution_mode == ExecutionMode::Compat =>
                {
                    Ok(())
                }
                Err(_) => match decode_numeric_address(dst_raw, ctx.common_event) {
                    Ok(addr) => {
                        let parsed = WolfInteger::parse_native_integer(&value)?;
                        self.write_number(addr, parsed, ctx)
                    }
                    Err(
                        ArithmeticError::MissingCommonContext(_)
                        | ArithmeticError::InvalidAddress(_),
                    ) if self.execution_mode == ExecutionMode::Compat => Ok(()),
                    Err(err) => Err(err.into()),
                },
            }
        }
    }
}
