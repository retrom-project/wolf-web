use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::tables::{
    classify_wolf_core_sys_str, classify_wolf_core_sys_var, classify_wolf_core_sys_var_write,
};
use super::types::{
    AssetReachabilityAudit, AudioCodecAudit, FontAuditSummary, GameConfigAndLayerAudit,
    OperandDomainAudit, ParamDomainAudit, RichTextAudit, SaveTargetAudit, UsageEntry,
    VideoCompatAudit, Wolf3xCompatAudit, merge_usage_map,
};

/// Audit summary for a single `Sys[N]` (`9_000_000+N`) or `SysS[N]` (`9_900_000+N`) slot (Rule 5).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemVarSlotAudit {
    pub index: i32,
    /// `"populated"`, `"zero_default_handled"`, or `"uninitialized"` in `wolf-core`.
    pub wolf_core_status: String,
    pub read_hits: u64,
    pub write_hits: u64,
    pub read_games: BTreeSet<String>,
    pub write_games: BTreeSet<String>,
    /// Games that READ this slot without any script write to it in that game.
    pub read_without_write_games: BTreeSet<String>,
    pub sample_read: String,
    #[serde(default)]
    pub sample_write: String,
}

/// Aggregated `Sys[N]` & `SysS[N]` uninitialized-read and unconsumed-write audit (Permanent Audit Rule 5).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemVarAudit {
    /// Per-slot `Sys[N]` (`9_000_000 + N`) audit entries for every read slot.
    #[serde(default)]
    pub sys_var_reads: BTreeMap<i32, SystemVarSlotAudit>,
    /// Per-slot `SysS[N]` (`9_900_000 + N`) audit entries for every read slot.
    #[serde(default)]
    pub sys_str_reads: BTreeMap<i32, SystemVarSlotAudit>,
    /// `Sys[N]` slots read without script write that `wolf-core` never initializes or handles.
    #[serde(default)]
    pub uninitialized_sys_var_reads: Vec<SystemVarSlotAudit>,
    /// `SysS[N]` slots read without script write that `wolf-core` never initializes or handles.
    #[serde(default)]
    pub uninitialized_sys_str_reads: Vec<SystemVarSlotAudit>,
    /// `Sys[N]` slots written by games that `wolf-core` classifies as `"uninitialized"` (informational).
    #[serde(default)]
    pub unconsumed_sys_var_writes: Vec<SystemVarSlotAudit>,
    /// `Sys[N]` slots `wolf-core` populates itself whose script writes are silently discarded
    /// (`wolf_core_status = "overwritten"`) or never read back (`"not_consumed"`).
    #[serde(default)]
    pub readonly_sys_var_writes: Vec<SystemVarSlotAudit>,
    /// `SysS[N]` slots written by games that `wolf-core` classifies as `"uninitialized"` (informational).
    #[serde(default)]
    pub unconsumed_sys_str_writes: Vec<SystemVarSlotAudit>,
}

impl SystemVarAudit {
    pub fn recompute_from_report(report: &AuditReport) -> Self {
        let mut out = Self::default();

        for (&idx, rd) in &report.sys_vars_read {
            let wr = report.sys_vars_write.get(&idx);
            let write_games = wr.map_or_else(Default::default, |u| u.games.clone());
            let read_without_write_games: BTreeSet<String> =
                rd.games.difference(&write_games).cloned().collect();
            let status = classify_wolf_core_sys_var(idx);
            let entry = SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.hits,
                write_hits: wr.map_or(0, |u| u.hits),
                read_games: rd.games.clone(),
                write_games,
                read_without_write_games: read_without_write_games.clone(),
                sample_read: rd.sample.clone(),
                sample_write: wr.map_or_else(Default::default, |u| u.sample.clone()),
            };
            if status == "uninitialized" && !read_without_write_games.is_empty() {
                out.uninitialized_sys_var_reads.push(entry.clone());
            }
            out.sys_var_reads.insert(idx, entry);
        }

        for (&idx, wr) in &report.sys_vars_write {
            let write_status = classify_wolf_core_sys_var_write(idx);
            if matches!(
                write_status,
                "overwritten" | "not_consumed" | "native_readonly"
            ) && !wr.games.is_empty()
            {
                let rd = report.sys_vars_read.get(&idx);
                let read_games = rd.map_or_else(Default::default, |u| u.games.clone());
                let read_without_write_games: BTreeSet<String> =
                    read_games.difference(&wr.games).cloned().collect();
                out.readonly_sys_var_writes.push(SystemVarSlotAudit {
                    index: idx,
                    wolf_core_status: write_status.to_owned(),
                    read_hits: rd.map_or(0, |u| u.hits),
                    write_hits: wr.hits,
                    read_games,
                    write_games: wr.games.clone(),
                    read_without_write_games,
                    sample_read: rd.map_or_else(Default::default, |u| u.sample.clone()),
                    sample_write: wr.sample.clone(),
                });
            }
            let status = classify_wolf_core_sys_var(idx);
            if status != "uninitialized" || wr.games.is_empty() {
                continue;
            }
            let rd = report.sys_vars_read.get(&idx);
            let read_games = rd.map_or_else(Default::default, |u| u.games.clone());
            let read_without_write_games: BTreeSet<String> =
                read_games.difference(&wr.games).cloned().collect();
            out.unconsumed_sys_var_writes.push(SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.map_or(0, |u| u.hits),
                write_hits: wr.hits,
                read_games,
                write_games: wr.games.clone(),
                read_without_write_games,
                sample_read: rd.map_or_else(Default::default, |u| u.sample.clone()),
                sample_write: wr.sample.clone(),
            });
        }

        // Actual WOLF `SysS[N]` lives at `9_900_000..=9_999_999` (stored in `high_sys_vars_*`).
        for (&raw_addr, rd) in &report.high_sys_vars_read {
            if !(9_900_000..=9_999_999).contains(&raw_addr) {
                continue;
            }
            let idx = raw_addr - 9_900_000;
            let wr = report.high_sys_vars_write.get(&raw_addr);
            let write_games = wr.map_or_else(Default::default, |u| u.games.clone());
            let read_without_write_games: BTreeSet<String> =
                rd.games.difference(&write_games).cloned().collect();
            let status = classify_wolf_core_sys_str(idx);
            let entry = SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.hits,
                write_hits: wr.map_or(0, |u| u.hits),
                read_games: rd.games.clone(),
                write_games,
                read_without_write_games: read_without_write_games.clone(),
                sample_read: rd.sample.clone(),
                sample_write: wr.map_or_else(Default::default, |u| u.sample.clone()),
            };
            if status == "uninitialized" && !read_without_write_games.is_empty() {
                out.uninitialized_sys_str_reads.push(entry.clone());
            }
            out.sys_str_reads.insert(idx, entry);
        }

        for (&raw_addr, wr) in &report.high_sys_vars_write {
            if !(9_900_000..=9_999_999).contains(&raw_addr) {
                continue;
            }
            let idx = raw_addr - 9_900_000;
            let status = classify_wolf_core_sys_str(idx);
            if status != "uninitialized" || wr.games.is_empty() {
                continue;
            }
            let rd = report.high_sys_vars_read.get(&raw_addr);
            let read_games = rd.map_or_else(Default::default, |u| u.games.clone());
            let read_without_write_games: BTreeSet<String> =
                read_games.difference(&wr.games).cloned().collect();
            out.unconsumed_sys_str_writes.push(SystemVarSlotAudit {
                index: idx,
                wolf_core_status: status.to_owned(),
                read_hits: rd.map_or(0, |u| u.hits),
                write_hits: wr.hits,
                read_games,
                write_games: wr.games.clone(),
                read_without_write_games,
                sample_read: rd.map_or_else(Default::default, |u| u.sample.clone()),
                sample_write: wr.sample.clone(),
            });
        }

        out
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditReport {
    pub root: String,
    pub games_scanned: Vec<String>,
    pub maps_scanned: usize,
    pub common_events_scanned: usize,
    pub commands_scanned: u64,
    pub routes_scanned: u64,
    pub failures: Vec<String>,
    /// `(opcode -> submode_signature -> UsageEntry)` for every opcode observed across all maps & CEs.
    pub opcode_submodes: BTreeMap<u32, BTreeMap<String, UsageEntry>>,
    /// Route sub-opcodes (`0..=255`) from both `MapEventPage.routes` and `op=201`, keyed as `"<code>(argc=<n>,src=<page|201>)"`.
    pub route_opcodes: BTreeMap<u8, BTreeMap<String, UsageEntry>>,
    /// System numeric variables `9_000_000 + N` read across commands & conditions.
    pub sys_vars_read: BTreeMap<i32, UsageEntry>,
    /// System numeric variables `9_000_000 + N` written across commands.
    pub sys_vars_write: BTreeMap<i32, UsageEntry>,
    /// System string variables `3_000_000 + N` read across commands & text escapes.
    pub sys_strs_read: BTreeMap<i32, UsageEntry>,
    /// System string variables `3_000_000 + N` written across commands.
    pub sys_strs_write: BTreeMap<i32, UsageEntry>,
    /// Actor property variables `9_1xx_xxP` (`prop = P` in `0..=9`) read.
    pub actor_props_read: BTreeMap<i32, UsageEntry>,
    /// Actor property variables `9_1xx_xxP` (`prop = P` in `0..=9`) written.
    pub actor_props_write: BTreeMap<i32, UsageEntry>,
    /// High system variables `9_200_000..=9_999_999` read.
    pub high_sys_vars_read: BTreeMap<i32, UsageEntry>,
    /// High system variables `9_200_000..=9_999_999` written.
    pub high_sys_vars_write: BTreeMap<i32, UsageEntry>,
    /// Inline text control codes (`\c`, `\s`, `\v`, `\f`, `\i`, `@1`, etc.) across `101`/`102`/`122`/`150`.
    pub text_control_codes: BTreeMap<String, UsageEntry>,
    /// `MapEventPage.flags` bit index (`0..=7`).
    pub page_flag_bits: BTreeMap<u8, UsageEntry>,
    /// `Page.conditions.trigger` values.
    pub page_triggers: BTreeMap<u8, UsageEntry>,
    /// `Page.conditions.conditions[i].op` values.
    pub page_cond_ops: BTreeMap<u8, UsageEntry>,
    /// `Page.movement.move_type` values.
    pub page_move_types: BTreeMap<u8, UsageEntry>,
    /// `Page.route_flags` values (when `routes` is non-empty).
    pub page_route_flags: BTreeMap<u8, UsageEntry>,
    /// Non-default page extras (`page_transfer`, `extra_features`, `shadow_graphic`, `collision_w/h`, `render_mode`, `tile_id`).
    pub page_extras: BTreeMap<String, UsageEntry>,
    /// `CommonEvent.condition.flags` values.
    pub common_cond_flags: BTreeMap<u8, UsageEntry>,
    /// TileSet `flags` bit index (`0..=31`) defined in `TileSetData.dat`.
    pub tile_flag_bits_defined: BTreeMap<u8, UsageEntry>,
    /// TileSet `flags` bit index (`0..=31`) actually placed on a map layer.
    pub tile_flag_bits_placed: BTreeMap<u8, UsageEntry>,
    /// `Game.dat` `word[index] -> value -> set of games`.
    pub game_dat_words: BTreeMap<usize, BTreeMap<i16, BTreeSet<String>>>,
    /// `Game.dat` `configuration[index] -> value -> set of games`.
    pub game_dat_config: BTreeMap<usize, BTreeMap<u8, BTreeSet<String>>>,
    /// Database summaries (`kind:version:types:compressed`).
    pub database_profiles: BTreeMap<String, UsageEntry>,
    /// Permanent Audit Rule 1: Static all-font vertical metrics audit across VFS fonts.
    #[serde(default)]
    pub font_audit: FontAuditSummary,
    /// Permanent Audit Rule 2: Static all-asset VFS reachability audit (tilesets, parallax, icons, static files).
    #[serde(default)]
    pub asset_audit: AssetReachabilityAudit,
    /// Permanent Audit Rule 4: `op=290` / `op=150` parameter domain & bounds audit + `op=121 real_math` & `op=174`.
    #[serde(default)]
    pub param_domain_audit: ParamDomainAudit,
    /// Permanent Audit Rule 5: `Sys[N]` & `SysS[N]` uninitialized-read audit against `wolf-core`.
    #[serde(default)]
    pub system_var_audit: SystemVarAudit,
    /// Permanent Audit Rule 6: `Game.dat` `configuration[0..42]` consumer audit, negative picture layers & `DatabaseType.tag`.
    #[serde(default)]
    pub config_layer_audit: GameConfigAndLayerAudit,
    /// Wave 13 Surface 2: Operand address-domain matrix and type-mismatch anomalies.
    #[serde(default)]
    pub operand_domain_audit: OperandDomainAudit,
    /// Wave 13 Surface 3: Exact rich-text & inline-escape coverage across scripts and databases.
    #[serde(default)]
    pub rich_text_audit: RichTextAudit,
    /// Wave 13 Surface 4: Save/load/patch target & trigger-context audit against `save_store.rs`.
    #[serde(default)]
    pub save_target_audit: SaveTargetAudit,
    /// Audio codec/container coverage audit across Map BGM/BGS, `op=140`, SysDB BGM/BGS/SE, and VFS.
    #[serde(default)]
    pub audio_codec_audit: AudioCodecAudit,
    /// Video container browser-compatibility audit across `op=150` video pictures and VFS video files.
    #[serde(default)]
    pub video_compat_audit: VideoCompatAudit,
    /// Permanent WOLF 3.x differential-compatibility signal audit (`cmp-3x`).
    #[serde(default)]
    pub wolf3x_compat_audit: Wolf3xCompatAudit,
}

impl AuditReport {
    /// Returns `true` when parsing succeeded with zero hard Rule 1 / Rule 2 / Rule 4 invariant violations.
    pub fn passed_invariants(&self) -> bool {
        self.failures.is_empty()
            && !self.font_audit.has_failures()
            && !self.asset_audit.has_critical_missing()
            && !self.param_domain_audit.has_violations()
    }

    /// Recomputes derived cross-game summaries (Rule 5 `SystemVarAudit` & Rule 6 `Game.dat` config slots).
    pub fn finalize_derived_audits(&mut self) {
        self.system_var_audit = SystemVarAudit::recompute_from_report(self);
        self.config_layer_audit
            .recompute_config_slots(&self.game_dat_config);
    }

    pub fn merge(&mut self, other: &Self) {
        self.games_scanned
            .extend(other.games_scanned.iter().cloned());
        self.maps_scanned += other.maps_scanned;
        self.common_events_scanned += other.common_events_scanned;
        self.commands_scanned += other.commands_scanned;
        self.routes_scanned += other.routes_scanned;
        self.failures.extend(other.failures.iter().cloned());

        for (&op, submap) in &other.opcode_submodes {
            let dst = self.opcode_submodes.entry(op).or_default();
            for (k, v) in submap {
                dst.entry(k.clone()).or_default().merge(v);
            }
        }
        for (&rc, submap) in &other.route_opcodes {
            let dst = self.route_opcodes.entry(rc).or_default();
            for (k, v) in submap {
                dst.entry(k.clone()).or_default().merge(v);
            }
        }
        merge_usage_map(&mut self.sys_vars_read, &other.sys_vars_read);
        merge_usage_map(&mut self.sys_vars_write, &other.sys_vars_write);
        merge_usage_map(&mut self.sys_strs_read, &other.sys_strs_read);
        merge_usage_map(&mut self.sys_strs_write, &other.sys_strs_write);
        merge_usage_map(&mut self.actor_props_read, &other.actor_props_read);
        merge_usage_map(&mut self.actor_props_write, &other.actor_props_write);
        merge_usage_map(&mut self.high_sys_vars_read, &other.high_sys_vars_read);
        merge_usage_map(&mut self.high_sys_vars_write, &other.high_sys_vars_write);
        merge_usage_map(&mut self.text_control_codes, &other.text_control_codes);
        merge_usage_map(&mut self.page_flag_bits, &other.page_flag_bits);
        merge_usage_map(&mut self.page_triggers, &other.page_triggers);
        merge_usage_map(&mut self.page_cond_ops, &other.page_cond_ops);
        merge_usage_map(&mut self.page_move_types, &other.page_move_types);
        merge_usage_map(&mut self.page_route_flags, &other.page_route_flags);
        merge_usage_map(&mut self.page_extras, &other.page_extras);
        merge_usage_map(&mut self.common_cond_flags, &other.common_cond_flags);
        merge_usage_map(
            &mut self.tile_flag_bits_defined,
            &other.tile_flag_bits_defined,
        );
        merge_usage_map(
            &mut self.tile_flag_bits_placed,
            &other.tile_flag_bits_placed,
        );
        merge_usage_map(&mut self.database_profiles, &other.database_profiles);

        for (&idx, vals) in &other.game_dat_words {
            let dst = self.game_dat_words.entry(idx).or_default();
            for (&val, games) in vals {
                dst.entry(val).or_default().extend(games.iter().cloned());
            }
        }
        for (&idx, vals) in &other.game_dat_config {
            let dst = self.game_dat_config.entry(idx).or_default();
            for (&val, games) in vals {
                dst.entry(val).or_default().extend(games.iter().cloned());
            }
        }
        self.font_audit.merge(&other.font_audit);
        self.asset_audit.merge(&other.asset_audit);
        self.param_domain_audit.merge(&other.param_domain_audit);
        self.config_layer_audit.merge(&other.config_layer_audit);
        self.operand_domain_audit.merge(&other.operand_domain_audit);
        self.rich_text_audit.merge(&other.rich_text_audit);
        self.save_target_audit.merge(&other.save_target_audit);
        self.audio_codec_audit.merge(&other.audio_codec_audit);
        self.video_compat_audit.merge(&other.video_compat_audit);
        self.wolf3x_compat_audit.merge(&other.wolf3x_compat_audit);
        self.finalize_derived_audits();
    }
}
