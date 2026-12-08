//! Offline WOLF RPG Editor multi-game corpus inspector and binary parser verifier.

#![forbid(unsafe_code)]

pub mod audit;
pub mod boot;
pub mod input_script;
pub mod inspect;
pub mod mount;
pub mod stress;

pub use audit::{
    audit_corpus, audit_game, format_audit_report_human, AuditReport, UsageEntry,
};
pub use boot::{
    boot_corpus, boot_corpus_with_options, boot_game, find_raw_control_code_leak,
    format_boot_corpus_report_human, format_boot_report_human, is_progress_save_path,
    BlockerSummary, BootCorpusOptions, BootCorpusReport, BootOptions, BootReport, DirSaveStore,
    InvariantReport, InvariantViolation, TickFrameReport, VfsAssetHost,
};
pub use input_script::{
    parse_dump_ticks, parse_input_script, InputAction, InputEvent, InputScript, InputScriptSampler,
    MouseButton,
};
pub use inspect::{
    format_corpus_report_human, format_game_report_human, inspect_corpus, inspect_game,
    CorpusReport, DatabaseSummary, GameReport, MediaInventory, ParseFailure,
};
pub use mount::{mount_game, IoStats, MountedGame};
pub use stress::{
    format_stress_corpus_report_human, format_stress_game_report_human, stress_corpus, stress_game,
    StressCorpusReport, StressGameReport, StressInvariantReport, StressOptions,
};
