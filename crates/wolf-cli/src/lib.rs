//! Offline WOLF RPG Editor multi-game corpus inspector and binary parser verifier.

#![forbid(unsafe_code)]

pub mod boot;
pub mod inspect;
pub mod mount;

pub use boot::{
    boot_corpus, boot_game, format_boot_corpus_report_human, format_boot_report_human,
    BlockerSummary, BootCorpusReport, BootOptions, BootReport, VfsAssetHost,
};
pub use inspect::{
    format_corpus_report_human, format_game_report_human, inspect_corpus, inspect_game,
    CorpusReport, DatabaseSummary, GameReport, MediaInventory, ParseFailure,
};
pub use mount::{mount_game, IoStats, MountedGame};
