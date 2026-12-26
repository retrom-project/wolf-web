//! Offline WOLF RPG Editor multi-game corpus inspector and binary parser verifier.

#![forbid(unsafe_code)]

pub mod audit;
pub mod boot;
pub mod input_script;
pub mod inspect;
pub mod mount;
pub mod perf;
pub mod stress;
pub mod synth_game;

pub use audit::{
    AssetReachabilityAudit, AssetReachabilityIssue, AuditReport, FontAuditSummary,
    FontMetricsAuditEntry, GameConfigAndLayerAudit, GameConfigSlotAudit, ParamDomainAudit,
    ParamDomainStat, ParamDomainViolation, PictureLayerBucketStat, SystemVarAudit,
    SystemVarSlotAudit, UsageEntry, audit_corpus, audit_corpus_with_dxa_keys,
    audit_corpus_with_options, audit_font_bytes, audit_game, audit_game_with_dxa_keys,
    audit_vfs_fonts, classify_wolf_core_sys_str, classify_wolf_core_sys_var,
    format_audit_report_human, is_wolf_core_consumed_game_dat_config,
};
pub use boot::{
    BlockerSummary, BootCorpusOptions, BootCorpusReport, BootOptions, BootReport,
    DEFAULT_ENTER_GAMEPLAY_TICKS, DirSaveStore, EnterGameplayDriver, InvariantReport,
    InvariantViolation, TickFrameReport, VfsAssetHost, boot_corpus, boot_corpus_with_options,
    boot_game, find_missing_inline_icon_paths, find_no_file_text_leak,
    find_overlapping_text_collisions, find_raw_control_code_leak, format_boot_corpus_report_human,
    format_boot_report_human, has_map_backdrop_quads, is_progress_save_path,
};
pub use input_script::{
    InputAction, InputEvent, InputScript, InputScriptSampler, MouseButton, parse_dump_ticks,
    parse_input_script,
};
pub use inspect::{
    CorpusReport, DatabaseSummary, GameFingerprint, GameReport, GenerationBucket,
    HEAVY_OGV_THRESHOLD_BYTES, MediaInventory, MediaSummary, ParseFailure,
    classify_generation_bucket, compute_game_fingerprint, format_corpus_report_human,
    format_game_report_human, inspect_corpus, inspect_corpus_with_dxa_keys,
    inspect_corpus_with_options, inspect_game, inspect_game_with_dxa_keys,
};
pub use mount::{
    IoStats, MountedGame, discover_corpus_targets, is_game_directory, mount_game,
    mount_game_with_dxa_keys,
};
pub use perf::{
    PerfMetrics, ResourcePeaks, TickLatencyStats, parse_proc_status_vm_hwm_bytes,
    read_peak_rss_bytes,
};
pub use stress::{
    StressCorpusReport, StressGameReport, StressInvariantReport, StressOptions,
    format_stress_corpus_report_human, format_stress_game_report_human, stress_corpus, stress_game,
};
pub use synth_game::{
    DEFAULT_SYNTH_BGM_SECONDS, SynthEntrySummary, SynthGameOptions, SynthGameReport,
    build_synth_game_entries, build_synth_game_zip, format_synth_game_report_human,
};
