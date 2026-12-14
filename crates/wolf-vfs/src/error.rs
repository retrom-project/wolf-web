use thiserror::Error;

pub type Result<T> = std::result::Result<T, VfsError>;

#[derive(Debug, Error)]
pub enum VfsError {
    #[error("I/O error: {0}")]
    Io(String),

    #[error("invalid virtual path '{path}': {reason}")]
    InvalidPath { path: String, reason: &'static str },

    #[error("asset not found: {0}")]
    NotFound(String),

    #[error("unsupported archive format: {0}")]
    UnsupportedArchive(String),

    #[error("corrupt archive ({context}): {detail}")]
    CorruptArchive {
        context: &'static str,
        detail: String,
    },

    #[error("decryption error: {0}")]
    Decryption(String),

    #[error("decompression error ({codec}): {detail}")]
    Decompression { codec: &'static str, detail: String },

    #[error("resource budget exceeded ({kind}): {actual} > {limit}")]
    BudgetExceeded {
        kind: &'static str,
        actual: u64,
        limit: u64,
    },

    #[error("path encoding error: {0}")]
    Encoding(String),
}

impl From<std::io::Error> for VfsError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}
