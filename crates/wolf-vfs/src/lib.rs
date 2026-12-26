//! Streaming virtual filesystem and multi-version WOLF RPG Editor archive decoder.
//!
//! Supports DXArchive v3/v4/v5 (WOLF 2.01 / 2.10), DXArchive v6 (WOLF 2.20),
//! DXArchive v8 7-byte CRC keystream (WOLF 2.225 / 3.00 / 3.14), DXArchive v8 WolfCrypt
//! (WOLF 3.31 / 3.50+ / Pro), `WOLFX` encrypted assets, and BasicData unprotection,
//! built exclusively on random-access streaming (`RandomAccessSource`) for `wasm32`
//! and native hosts.

#![forbid(unsafe_code)]

pub mod compression;
pub mod crypto;
pub mod dxa;
pub mod error;
pub mod path;
pub mod source;
pub mod vfs;
pub mod wolfx;

pub use compression::{decode_dx_huffman, decode_dx_lz, decode_segmented_huffman};
pub use crypto::{
    BasicDataKind, ENCRYPTED_GUIDELINES_NOTICE, ProDxArcKey, WolfAes, aes_body_len_for_version,
    derive_pro_dxarc_key, unprotect_basic_data, unprotect_database_project, unprotect_map_data,
};
pub use dxa::{
    ArchiveLimits, ArchiveOptions, ArchiveProfile, DxaArchive, DxaEntry, WolfVersionHint,
};
pub use error::{Result, VfsError};
pub use path::{lookup_key, normalize_path, strip_data_prefix};
#[cfg(not(target_arch = "wasm32"))]
pub use source::FileSource;
pub use source::{CountingReadSource, MemorySource, RandomAccessSource, SliceSource};
pub use vfs::{MountPriority, MountedArchiveInfo, VfsEntry, WolfVersionInfo, WolfVfs};
pub use wolfx::{WOLFX_MAGIC, decrypt_wolfx, decrypt_wolfx_with_key, is_valid_sfnt, is_wolfx};
