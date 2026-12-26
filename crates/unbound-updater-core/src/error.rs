use std::fmt;
use std::io;

pub type UpdateResult<T> = Result<T, UpdateError>;

#[derive(Debug)]
pub enum UpdateError {
    InvalidVersion(String),
    UnsupportedTarget(String),
    Transport(String),
    ReleaseNotFound(String),
    MissingChecksum(String),
    ChecksumMismatch {
        asset: String,
        expected: String,
        actual: String,
    },
    Extract(String),
    MissingArtifact(String),
    UnsafePath(String),
    InvalidManifest(String),
    Delta(String),
    Signature(String),
    InstallFailed {
        message: String,
        rolled_back: bool,
    },
    ExternalUpdater(String),
    Io(io::Error),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVersion(raw) => write!(f, "invalid semantic version `{raw}`"),
            Self::UnsupportedTarget(target) => {
                write!(f, "unsupported release platform or architecture: {target}")
            }
            Self::Transport(msg) => write!(f, "release source transport failed: {msg}"),
            Self::ReleaseNotFound(msg) => write!(f, "release not found: {msg}"),
            Self::MissingChecksum(asset) => {
                write!(f, "checksum manifest missing entry for `{asset}`")
            }
            Self::ChecksumMismatch {
                asset,
                expected,
                actual,
            } => write!(
                f,
                "SHA-256 mismatch for `{asset}`: expected {expected}, actual {actual}"
            ),
            Self::Extract(msg) => write!(f, "archive extraction failed: {msg}"),
            Self::MissingArtifact(name) => {
                write!(f, "extracted bundle missing required artifact `{name}`")
            }
            Self::UnsafePath(path) => write!(f, "unsafe relative path rejected: `{path}`"),
            Self::InvalidManifest(msg) => write!(f, "invalid update manifest: {msg}"),
            Self::Delta(msg) => write!(f, "delta patch operation failed: {msg}"),
            Self::Signature(msg) => write!(f, "manifest signature verification failed: {msg}"),
            Self::InstallFailed {
                message,
                rolled_back,
            } => write!(
                f,
                "atomic install failed (rolled_back={rolled_back}): {message}"
            ),
            Self::ExternalUpdater(msg) => write!(f, "external updater handoff failed: {msg}"),
            Self::Io(err) => write!(f, "filesystem error during self update: {err}"),
        }
    }
}

impl std::error::Error for UpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for UpdateError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
