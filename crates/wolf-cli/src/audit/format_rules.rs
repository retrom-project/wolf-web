use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::format::format_game_list;
use super::report::AuditReport;
use super::tables::is_known_noop_game_dat_config;
use super::types::UsageEntry;

fn format_usage_subsection(
    out: &mut String,
    heading: &str,
    map: &BTreeMap<String, UsageEntry>,
    key_width: usize,
) {
    if map.is_empty() {
        return;
    }
    let _ = writeln!(out, "  [{heading}]:");
    for (k, u) in map {
        let _ = writeln!(
            out,
            "    {k:<key_width$} | games={:2} hits={:5} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
}

fn format_param_domain_subsections(out: &mut String, pa: &super::types::ParamDomainAudit) {
    format_usage_subsection(
        out,
        "op=121 real_math (flags & 0x02)",
        &pa.real_math_121,
        18,
    );
    if pa.return_to_title_174.hits > 0 {
        let _ = writeln!(
            out,
            "  [op=174 ReturnToTitle]: games={} hits={} | sample: {}",
            pa.return_to_title_174.games.len(),
            pa.return_to_title_174.hits,
            pa.return_to_title_174.sample
        );
    }
    if pa.attached_choice_101_102.hits > 0 {
        let _ = writeln!(
            out,
            "  [101->102 attached choice]: games={} hits={} | sample: {}",
            pa.attached_choice_101_102.games.len(),
            pa.attached_choice_101_102.hits,
            pa.attached_choice_101_102.sample
        );
    }
    if pa.choice_sys20_in_branch.hits > 0 {
        let _ = writeln!(
            out,
            "  [102 branch Sys[20] reads]: games={} hits={} | sample: {}",
            pa.choice_sys20_in_branch.games.len(),
            pa.choice_sys20_in_branch.hits,
            pa.choice_sys20_in_branch.sample
        );
    }
    format_usage_subsection(
        out,
        "op=102 choice cancel modes (cancel_nibble - 2)",
        &pa.choice_102_cancel_modes,
        34,
    );
    if pa.indirect_str_122_mode2.hits > 0 {
        let _ = writeln!(
            out,
            "  [op=122 mode=2 indirect str]: games={} hits={} | sample: {}",
            pa.indirect_str_122_mode2.games.len(),
            pa.indirect_str_122_mode2.hits,
            pa.indirect_str_122_mode2.sample
        );
    }
    format_usage_subsection(
        out,
        "op=150 suppressed rotation (window / pre-230 string)",
        &pa.suppressed_pic_rotation_150,
        18,
    );
    format_usage_subsection(
        out,
        "scaled cursor controls (base_draw_scale>=2: 320x240 / cfg[32]>=2 / cfg[21]>=2)",
        &pa.scaled_320x240_cursor_controls,
        18,
    );
    format_usage_subsection(
        out,
        "DB deferred expansion templates (e.g. UDB \\cself[]/\\cdb[]/\\udb[])",
        &pa.db_expansion_templates,
        22,
    );
    if pa.map_zoom_out_290.hits > 0 {
        let _ = writeln!(
            out,
            "  [op=290 0x02 map zoom-out (< 100%)]: games={} hits={} | sample: {}",
            pa.map_zoom_out_290.games.len(),
            pa.map_zoom_out_290.hits,
            pa.map_zoom_out_290.sample
        );
    }
    format_usage_subsection(
        out,
        "op=150 b0=0x30 generated <...> window/shape tags",
        &pa.generated_window_tags_150,
        22,
    );
    format_usage_subsection(
        out,
        "op=150 file-picture <...> tags (<SCREENSHOT>/<MAP_SCREENSHOT>/<CUT/...>)",
        &pa.picture_tags_150,
        28,
    );
    format_usage_subsection(
        out,
        "op=112 / op=210 / op=300 string-operand DatabaseAddress refs",
        &pa.string_operand_db_refs,
        22,
    );
    format_usage_subsection(
        out,
        "MapEvent op=210 / op=300 / op=112 cself (1_600_000..=1_699_999) refs",
        &pa.map_event_cself_calls,
        22,
    );
    format_usage_subsection(
        out,
        "op=123 / op=124 gamepad button checks (301..=315)",
        &pa.gamepad_button_checks,
        22,
    );
    if !pa.silent_fallbacks.is_empty() {
        out.push_str("  [Wave 13 Surface 1: silent fallbacks / unhandled submodes]:\n");
        for (k, u) in &pa.silent_fallbacks {
            let _ = writeln!(
                out,
                "    ~ {k:<36} | games={:2} hits={:5} | sample: {} | in: {}",
                u.games.len(),
                u.hits,
                u.sample,
                format_game_list(&u.games)
            );
        }
    }
}

pub(super) fn format_param_domain_section(out: &mut String, r: &AuditReport) {
    let pa = &r.param_domain_audit;
    let _ = writeln!(
        out,
        "\n--- op=150 / op=290 Parameter Domain Audit (Rule 4: domains={}, hard_violations={}, 121_real_math_forms={}, 174_return_to_title_games={}) ---",
        pa.domains.len(),
        pa.violations.len(),
        pa.real_math_121.len(),
        pa.return_to_title_174.games.len(),
    );
    for v in pa.violations.iter().take(32) {
        let _ = writeln!(
            out,
            "  ! [param_violation] {} op={} ({}) {}={} expected {} | {}",
            v.game, v.opcode, v.submode, v.param, v.value, v.expected, v.source
        );
    }
    if pa.violations.len() > 32 {
        let _ = writeln!(
            out,
            "  ... and {} more param violations",
            pa.violations.len() - 32
        );
    }
    for (k, st) in &pa.domains {
        let _ = writeln!(
            out,
            "  {k:<26} | games={:2} hits={:6} range=[{}..={}] zero={} neg={} out_typ={} | min_s: {} | max_s: {}",
            st.games.len(),
            st.hits,
            st.min,
            st.max,
            st.zero_hits,
            st.negative_hits,
            st.outside_typical_hits,
            st.min_sample,
            st.max_sample,
        );
    }
    format_param_domain_subsections(out, pa);
}

pub(super) fn format_sysvar_and_config_sections(out: &mut String, r: &AuditReport) {
    // Permanent Audit Rule 5: Sys[N] & SysS[N] Uninitialized-Read & Unconsumed-Write Audit
    let sa = &r.system_var_audit;
    let _ = writeln!(
        out,
        "\n--- Sys[N] & SysS[N] Uninitialized-Read & Unconsumed-Write Audit (Rule 5: sys_read_slots={}, syss_read_slots={}, uninit_sys_reads={}, uninit_syss_reads={}, unconsumed_sys_writes={}, unconsumed_syss_writes={}) ---",
        sa.sys_var_reads.len(),
        sa.sys_str_reads.len(),
        sa.uninitialized_sys_var_reads.len(),
        sa.uninitialized_sys_str_reads.len(),
        sa.unconsumed_sys_var_writes.len(),
        sa.unconsumed_sys_str_writes.len(),
    );
    for slot in &sa.uninitialized_sys_var_reads {
        let _ = writeln!(
            out,
            "  ~ [uninit_sys]  Sys[{:3}] read_no_write_games={} (read_g={}, write_g={}, read_h={}) | sample: {}",
            slot.index,
            slot.read_without_write_games.len(),
            slot.read_games.len(),
            slot.write_games.len(),
            slot.read_hits,
            slot.sample_read,
        );
    }
    for slot in &sa.uninitialized_sys_str_reads {
        let _ = writeln!(
            out,
            "  ~ [uninit_syss] SysS[{:3}] read_no_write_games={} (read_g={}, write_g={}, read_h={}) | sample: {}",
            slot.index,
            slot.read_without_write_games.len(),
            slot.read_games.len(),
            slot.write_games.len(),
            slot.read_hits,
            slot.sample_read,
        );
    }
    for slot in &sa.unconsumed_sys_var_writes {
        let _ = writeln!(
            out,
            "  ~ [unconsumed_sys_w]  Sys[{:3}] write_games={} (write_h={}, read_g={}, read_h={}) | sample: {}",
            slot.index,
            slot.write_games.len(),
            slot.write_hits,
            slot.read_games.len(),
            slot.read_hits,
            slot.sample_write,
        );
    }
    for slot in &sa.unconsumed_sys_str_writes {
        let _ = writeln!(
            out,
            "  ~ [unconsumed_syss_w] SysS[{:3}] write_games={} (write_h={}, read_g={}, read_h={}) | sample: {}",
            slot.index,
            slot.write_games.len(),
            slot.write_hits,
            slot.read_games.len(),
            slot.read_hits,
            slot.sample_write,
        );
    }
    for slot in &sa.readonly_sys_var_writes {
        let _ = writeln!(
            out,
            "  ~ [readonly_sys_w:{}] Sys[{:3}] write_games={} (write_h={}, read_g={}, read_h={}) | sample: {} | in: {}",
            slot.wolf_core_status,
            slot.index,
            slot.write_games.len(),
            slot.write_hits,
            slot.read_games.len(),
            slot.read_hits,
            slot.sample_write,
            format_game_list(&slot.write_games),
        );
    }

    // Permanent Audit Rule 6: Game.dat configuration[0..], Negative Picture Layers & DatabaseType.tag
    let ca = &r.config_layer_audit;
    let _ = writeln!(
        out,
        "\n--- Game.dat Config[0..], Negative Picture Layers & DB Tags Audit (Rule 6: consumed_cfg={}, unconsumed_nonzero_cfg={}, pic_buckets={}, db_tags={}) ---",
        ca.consumed_config_slots.len(),
        ca.unconsumed_config_slots.len(),
        ca.picture_layer_buckets.len(),
        ca.database_type_tags.len(),
    );
    for slot in &ca.unconsumed_config_slots {
        let vals: Vec<String> = slot
            .distinct_values
            .iter()
            .map(|(v, gs)| format!("{v}({})", gs.len()))
            .collect();
        let tag = if is_known_noop_game_dat_config(slot.index) {
            "unconsumed_cfg:known_noop"
        } else {
            "unconsumed_cfg:UNKNOWN"
        };
        let _ = writeln!(
            out,
            "  ~ [{tag}] cfg[{:2}]: {}",
            slot.index,
            vals.join(", ")
        );
    }
    for (bucket, st) in &ca.picture_layer_buckets {
        let _ = writeln!(
            out,
            "  [pic_layer] {bucket:<28} | games={:2} hits={:6} id=[{}..={}] | sample: {}",
            st.games.len(),
            st.hits,
            st.min_id,
            st.max_id,
            st.sample,
        );
    }
    format_usage_subsection(out, "DatabaseType.tag", &ca.database_type_tags, 24);
}

fn format_rich_text_and_save_sections(out: &mut String, r: &AuditReport) {
    // Wave 13 Surface 3: Rich-Text & Inline-Escape Coverage Matrix
    let ra = &r.rich_text_audit;
    let _ = writeln!(
        out,
        "\n--- Rich-Text & Escape Matrix (Wave 13 Surface 3: script_codes={}, db_codes={}, scale_cfg14_keys={}, inline_img_tags={}, malformed_inline_img_tags={}) ---",
        ra.controls_by_status.len(),
        ra.db_controls_by_status.len(),
        ra.scale_cfg14_matrix.len(),
        ra.inline_image_tags.len(),
        ra.malformed_inline_image_tags.len(),
    );
    for (k, u) in &ra.controls_by_status {
        if k.starts_with("unrecognized_skipped:") || k.starts_with("noop_parsed:") {
            let _ = writeln!(
                out,
                "  ~ [rt_script] {k:<34} | games={:2} hits={:5} | sample: {}",
                u.games.len(),
                u.hits,
                u.sample
            );
        }
    }
    for (k, u) in &ra.db_controls_by_status {
        if k.starts_with("unrecognized_skipped:") || k.starts_with("noop_parsed:") {
            let _ = writeln!(
                out,
                "  ~ [rt_db]     {k:<34} | games={:2} hits={:5} | sample: {}",
                u.games.len(),
                u.hits,
                u.sample
            );
        }
    }
    format_usage_subsection(
        out,
        "inline \\img[] / \\imgS[] <CUT>/<DIV>/<ANIME> tags",
        &ra.inline_image_tags,
        34,
    );
    for (k, u) in &ra.malformed_inline_image_tags {
        let _ = writeln!(
            out,
            "  ! [rt_inline_img_malformed] {k:<34} | games={:2} hits={:5} | sample: {} | in: {}",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games),
        );
    }
    format_usage_subsection(
        out,
        "scale x cfg14 layout-control matrix",
        &ra.scale_cfg14_matrix,
        32,
    );

    // Wave 13 Surface 4: Save Target & Trigger-Context Audit
    let sva = &r.save_target_audit;
    let _ = writeln!(
        out,
        "\n--- Save Target & Trigger Audit (Wave 13 Surface 4: entries={}, review_flags={}, prebundled_vfs_saves={}) ---",
        sva.entries.len(),
        sva.review_flags.len(),
        sva.prebundled_save_files.len(),
    );
    for (k, u) in &sva.prebundled_save_files {
        let _ = writeln!(
            out,
            "  [prebundled_save] {k:<44} | games={:2} hits={:5} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
    for (k, u) in &sva.entries {
        let _ = writeln!(
            out,
            "  [save_target] {k:<48} | games={:2} hits={:5} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
    for (k, u) in &sva.review_flags {
        let _ = writeln!(
            out,
            "  ~ [save_flag] {k:<48} | games={:2} hits={:5} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
}

pub(super) fn format_surface_and_media_sections(out: &mut String, r: &AuditReport) {
    // Wave 13 Surface 2: Operand Address-Domain Matrix & Type-Mismatch Anomalies
    let oa = &r.operand_domain_audit;
    let _ = writeln!(
        out,
        "\n--- Operand Domain Audit (Wave 13 Surface 2: matrix_keys={}, anomalies={}) ---",
        oa.matrix.len(),
        oa.anomalies.len(),
    );
    for (k, u) in &oa.anomalies {
        let _ = writeln!(
            out,
            "  ~ [operand_anomaly] {k:<44} | games={:2} hits={:5} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample
        );
    }
    for (k, u) in &oa.high_address_operands {
        let _ = writeln!(
            out,
            "  ~ [high_addr] {k:<44} | games={:2} hits={:5} | sample: {} | in: {}",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games)
        );
    }

    format_rich_text_and_save_sections(out, r);

    // Proactive Audio Codec/Container Coverage Audit
    let aca = &r.audio_codec_audit;
    let _ = writeln!(
        out,
        "\n--- Audio Codec/Container Coverage Audit (supported_exts={}, unsupported_exts={}) ---",
        aca.supported_extensions.len(),
        aca.unsupported_extensions.len(),
    );
    for (ext, u) in &aca.supported_extensions {
        let _ = writeln!(
            out,
            "  [audio_supported]   .{ext:<10} | games={:2} hits={:6} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample,
        );
    }
    for (ext, u) in &aca.unsupported_extensions {
        let _ = writeln!(
            out,
            "  ! [unsupported_audio] .{ext:<10} | games={:2} hits={:6} | sample: {} | in: {}",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games),
        );
    }

    // Proactive Video Container Browser-Compatibility Audit
    let vca = &r.video_compat_audit;
    let _ = writeln!(
        out,
        "\n--- Video Container Browser-Compatibility Audit (browser_native_exts={}, browser_incompatible_exts={}) ---",
        vca.browser_native.len(),
        vca.browser_incompatible.len(),
    );
    for (ext, u) in &vca.browser_native {
        let _ = writeln!(
            out,
            "  [video_browser_native] .{ext:<10} | games={:2} hits={:6} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample,
        );
    }
    for (ext, u) in &vca.browser_incompatible {
        let _ = writeln!(
            out,
            "  ! [browser_incompatible_video] .{ext:<10} | games={:2} hits={:6} | sample: {} | in: {}",
            u.games.len(),
            u.hits,
            u.sample,
            format_game_list(&u.games),
        );
    }

    // Permanent WOLF 3.x Differential Compatibility Audit (`cmp-3x`)
    let w3x = &r.wolf3x_compat_audit;
    let _ = writeln!(
        out,
        "\n--- WOLF 3.x Differential Compatibility Signals (cmp-3x: signal_classes={}) ---",
        w3x.signals.len(),
    );
    for (k, u) in &w3x.signals {
        let _ = writeln!(
            out,
            "  [cmp3x_signal] {k:<44} | games={:2} hits={:5} | sample: {}",
            u.games.len(),
            u.hits,
            u.sample,
        );
    }
}
