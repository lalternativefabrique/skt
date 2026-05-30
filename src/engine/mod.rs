//! Shared engine: HTTP, checksum, extract, cache, reporter, platform, and
//! the install orchestration the backends plug into.

pub mod cache;
pub mod checksum;
pub mod exec_env;
pub mod extract;
pub mod http;
pub mod inventory;
pub mod platform;
pub mod reporter;

use thiserror::Error;

pub use platform::Target;

/// Engine-level errors. The CLI wraps these with `anyhow` for top-level
/// reporting; inside the engine we keep them typed and explicit.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("io: {0}")]
    Io(#[source] std::io::Error),

    #[error("http: {0}")]
    Http(String),

    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("unsupported archive: {0}")]
    UnsupportedArchive(String),

    #[error("extract: {0}")]
    Extract(String),

    #[error("cache: {0}")]
    Cache(String),

    #[error("unsupported platform: {0}")]
    UnsupportedPlatform(String),

    #[error("version resolve: {0}")]
    Resolve(String),

    #[error("binary not located: {0}")]
    Locate(String),

    #[error("unknown tool: {0}")]
    UnknownTool(String),
}

/// What a backend tells the engine to fetch for a resolved version.
pub struct Artifact {
    /// Download URL of the archive.
    pub url: String,
    /// Expected sha256 hex of the archive.
    pub sha256: String,
    /// Archive filename (used to infer the format).
    pub filename: String,
}
