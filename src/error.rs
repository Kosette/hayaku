use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, HayakuError>;

#[derive(Debug, Error)]
pub enum HayakuError {
    #[error("I/O error at {path:?}: {source}")]
    IoPath {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON parse error in {context}: {source}")]
    Json {
        context: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("Couldn't find manifest for '{0}'")]
    ManifestNotFound(String),

    #[error("Invalid app specification '{0}': {1}")]
    InvalidSpec(String, String),

    #[error("Bucket '{0}' not found")]
    BucketNotFound(String),

    #[error("Bucket '{0}' already exists")]
    BucketAlreadyExists(String),

    #[error("Unknown bucket '{0}'. Provide a git repository URL or run `hk bucket known`")]
    UnknownBucket(String),

    #[error("App '{0}' is not installed")]
    AppNotInstalled(String),

    #[error("App '{0}' ({1}) is already installed. Use --force or `hk update {0}`")]
    AppAlreadyInstalled(String, String),

    #[error("Dependency cycle detected: {0}")]
    DependencyCycle(String),

    #[error("Download failed for '{url}': {message}")]
    Download { url: String, message: String },

    #[error("Hash mismatch for '{file}': expected {expected}, got {actual}")]
    HashMismatch {
        file: String,
        expected: String,
        actual: String,
    },

    #[error("Extraction failed for '{archive}': {message}")]
    Extract { archive: String, message: String },

    #[error("Git operation failed for '{repo}': {message}")]
    Git { repo: String, message: String },

    #[error("App '{0}' is currently locked by another process")]
    LockBusy(String),

    #[error(
        "Unsupported command '{0}': hayaku (hk) is a pure-native Scoop replacement and does not delegate to PowerShell scoop"
    )]
    UnsupportedCommand(String),

    #[error("Operation cancelled by user")]
    Cancelled,

    #[error("Platform operation failed: {0}")]
    Platform(String),

    #[error("External tool '{tool}' failed: {message}")]
    ExternalTool { tool: String, message: String },

    #[error("{0}")]
    Other(String),
}

impl HayakuError {
    pub fn io_path(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::IoPath {
            path: path.into(),
            source,
        }
    }
}
