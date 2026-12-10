use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Byte stream domain in which an offset or span is measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Domain {
    /// Stored input bytes (after optional guideline notice stripping).
    Stored,
    /// Prefix-preserving reconstructed stream (identical to `Stored` for
    /// uncompressed files, and prefix + decompressed payload for LZ4 files).
    Reconstructed,
}

/// Errors produced while decoding or validating WOLF 2.x / 3.x data files.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DataError {
    #[error("{domain:?} offset 0x{offset:x}: {message}")]
    Parse {
        offset: usize,
        domain: Domain,
        message: String,
    },

    #[error(
        "{domain:?} offset 0x{offset:x}: unexpected end of input (needed {needed} bytes, remaining {remaining})"
    )]
    Truncated {
        offset: usize,
        domain: Domain,
        needed: usize,
        remaining: usize,
    },

    #[error("{domain:?} offset 0x{offset:x}: unexpected trailing bytes ({remaining} remaining)")]
    TrailingBytes {
        offset: usize,
        domain: Domain,
        remaining: usize,
    },

    #[error(
        "{domain:?} offset 0x{offset:x}: resource budget exceeded ({kind}): {actual} > {limit}"
    )]
    BudgetExceeded {
        offset: usize,
        domain: Domain,
        kind: &'static str,
        actual: usize,
        limit: usize,
    },

    #[error("{domain:?} offset 0x{offset:x}: LZ4 error: {message}")]
    Lz4 {
        offset: usize,
        domain: Domain,
        message: String,
    },

    #[error("{domain:?} offset 0x{offset:x}: invalid text encoding ({encoding}): {message}")]
    InvalidEncoding {
        offset: usize,
        domain: Domain,
        encoding: &'static str,
        message: String,
    },
}

impl DataError {
    pub fn parse(offset: usize, domain: Domain, message: impl Into<String>) -> Self {
        Self::Parse {
            offset,
            domain,
            message: message.into(),
        }
    }

    pub fn offset(&self) -> usize {
        match self {
            Self::Parse { offset, .. }
            | Self::Truncated { offset, .. }
            | Self::TrailingBytes { offset, .. }
            | Self::BudgetExceeded { offset, .. }
            | Self::Lz4 { offset, .. }
            | Self::InvalidEncoding { offset, .. } => *offset,
        }
    }

    pub fn domain(&self) -> Domain {
        match self {
            Self::Parse { domain, .. }
            | Self::Truncated { domain, .. }
            | Self::TrailingBytes { domain, .. }
            | Self::BudgetExceeded { domain, .. }
            | Self::Lz4 { domain, .. }
            | Self::InvalidEncoding { domain, .. } => *domain,
        }
    }

    pub(crate) fn shift_offset(mut self, delta: usize) -> Self {
        match &mut self {
            Self::Parse { offset, .. }
            | Self::Truncated { offset, .. }
            | Self::TrailingBytes { offset, .. }
            | Self::BudgetExceeded { offset, .. }
            | Self::Lz4 { offset, .. }
            | Self::InvalidEncoding { offset, .. } => {
                *offset = offset.saturating_add(delta);
            }
        }
        self
    }
}

pub type Result<T> = std::result::Result<T, DataError>;
