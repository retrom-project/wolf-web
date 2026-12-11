//! Offline WOLF RPG Editor multi-game corpus inspector and binary parser verifier.

#![forbid(unsafe_code)]

pub mod audit;
pub mod boot;
pub mod input_script;
pub mod inspect;
pub mod mount;
pub mod stress;

pub use audit::{
    audit_corpus, audit_corpus_with_dxa_keys, audit_font_bytes, audit_game,
    audit_game_with_dxa_keys, audit_vfs_fonts, classify_wolf_core_sys_str,
    classify_wolf_core_sys_var, format_audit_report_human, is_wolf_core_consumed_game_dat_config,
    AssetReachabilityAudit, AssetReachabilityIssue, AuditReport, FontAuditSummary,
    FontMetricsAuditEntry, GameConfigAndLayerAudit, GameConfigSlotAudit, ParamDomainAudit,
    ParamDomainStat, ParamDomainViolation, PictureLayerBucketStat, SystemVarAudit,
    SystemVarSlotAudit, UsageEntry,
};
pub use boot::{
    boot_corpus, boot_corpus_with_options, boot_game, find_missing_inline_icon_paths,
    find_no_file_text_leak, find_overlapping_text_collisions, find_raw_control_code_leak,
    format_boot_corpus_report_human, format_boot_report_human, has_map_backdrop_quads,
    is_progress_save_path, BlockerSummary, BootCorpusOptions, BootCorpusReport, BootOptions,
    BootReport, DirSaveStore, EnterGameplayDriver, InvariantReport, InvariantViolation,
    TickFrameReport, VfsAssetHost, DEFAULT_ENTER_GAMEPLAY_TICKS,
};
pub use input_script::{
    parse_dump_ticks, parse_input_script, InputAction, InputEvent, InputScript, InputScriptSampler,
    MouseButton,
};
pub use inspect::{
    format_corpus_report_human, format_game_report_human, inspect_corpus,
    inspect_corpus_with_dxa_keys, inspect_game, inspect_game_with_dxa_keys, CorpusReport,
    DatabaseSummary, GameReport, MediaInventory, ParseFailure,
};
pub use mount::{mount_game, mount_game_with_dxa_keys, IoStats, MountedGame};
pub use stress::{
    format_stress_corpus_report_human, format_stress_game_report_human, stress_corpus, stress_game,
    StressCorpusReport, StressGameReport, StressInvariantReport, StressOptions,
};
