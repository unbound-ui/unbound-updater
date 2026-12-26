use std::fmt;
use std::io;

use unbound_updater_core::UpdateError;

pub type UpdaterResult<T> = Result<T, UpdaterError>;

#[derive(Debug)]
pub enum UpdaterError {
    InvalidConfig(String),
    InvalidUrl(String),
    Network {
        message: String,
        status_code: Option<u16>,
        is_network_related: bool,
    },
    SuspectedHijack {
        message: String,
        status_code: Option<u16>,
        content_type: Option<String>,
    },
    RateLimited {
        message: String,
        status_code: u16,
    },
    RedirectLoop(String),
    AlreadyInProgress {
        active_job_id: u64,
    },
    Paused,
    Cancelled,
    ManagedReadOnlyInstall {
        target_dir: String,
    },
    Handoff(String),
    CoreUpdate(UpdateError),
    Io(io::Error),
}

impl UpdaterError {
    #[must_use]
    pub const fn is_network_related(&self) -> bool {
        matches!(
            self,
            Self::Network {
                is_network_related: true,
                ..
            } | Self::SuspectedHijack { .. }
                | Self::RateLimited { .. }
                | Self::RedirectLoop(_)
                | Self::CoreUpdate(UpdateError::Transport(_))
        )
    }

    #[must_use]
    pub const fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Network {
                status_code: Some(404),
                ..
            }
        )
    }

    #[must_use]
    pub const fn is_suspected_hijack(&self) -> bool {
        matches!(self, Self::SuspectedHijack { .. })
    }

    #[must_use]
    pub const fn is_rate_limited(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::Network {
                    status_code: Some(429),
                    ..
                }
        )
    }

    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::SuspectedHijack { .. }
                | Self::RateLimited { .. }
                | Self::Network {
                    is_network_related: true,
                    ..
                }
        )
    }

    #[must_use]
    pub const fn is_security_or_integrity_error(&self) -> bool {
        matches!(
            self,
            Self::SuspectedHijack { .. }
                | Self::RedirectLoop(_)
                | Self::CoreUpdate(
                    UpdateError::Signature(_)
                        | UpdateError::ChecksumMismatch { .. }
                        | UpdateError::MissingChecksum(_)
                        | UpdateError::UnsafePath(_)
                        | UpdateError::InvalidManifest(_)
                        | UpdateError::InvalidVersion(_)
                )
        )
    }

    #[must_use]
    pub const fn http_status_code(&self) -> Option<u16> {
        match self {
            Self::Network { status_code, .. } | Self::SuspectedHijack { status_code, .. } => {
                *status_code
            }
            Self::RateLimited { status_code, .. } => Some(*status_code),
            _ => None,
        }
    }

    #[must_use]
    pub fn network(message: impl Into<String>, status_code: Option<u16>) -> Self {
        Self::Network {
            message: message.into(),
            status_code,
            is_network_related: status_code != Some(404),
        }
    }

    #[must_use]
    pub fn http_status(message: impl Into<String>, status_code: u16) -> Self {
        Self::Network {
            message: message.into(),
            status_code: Some(status_code),
            is_network_related: status_code != 404,
        }
    }

    #[must_use]
    pub fn suspected_hijack(
        message: impl Into<String>,
        status_code: Option<u16>,
        content_type: Option<String>,
    ) -> Self {
        Self::SuspectedHijack {
            message: message.into(),
            status_code,
            content_type,
        }
    }

    #[must_use]
    pub fn rate_limited(message: impl Into<String>, status_code: u16) -> Self {
        Self::RateLimited {
            message: message.into(),
            status_code,
        }
    }
}

impl fmt::Display for UpdaterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid network or updater config: {msg}"),
            Self::InvalidUrl(msg) => write!(f, "invalid URL: {msg}"),
            Self::Network {
                message,
                status_code: Some(404),
                is_network_related: false,
            } => write!(f, "resource not found (HTTP 404): {message}"),
            Self::Network {
                message,
                status_code: Some(code),
                ..
            } => write!(f, "network error (HTTP {code}): {message}"),
            Self::Network {
                message,
                status_code: None,
                ..
            } => write!(f, "network error: {message}"),
            Self::SuspectedHijack {
                message,
                status_code,
                content_type,
            } => {
                write!(f, "suspected response hijack")?;
                if let Some(code) = status_code {
                    write!(f, " (HTTP {code})")?;
                }
                if let Some(ct) = content_type.as_deref() {
                    write!(f, " [{ct}]")?;
                }
                write!(f, ": {message}")
            }
            Self::RateLimited {
                message,
                status_code,
            } => write!(f, "rate limited (HTTP {status_code}): {message}"),
            Self::RedirectLoop(msg) => write!(f, "redirect loop detected: {msg}"),
            Self::AlreadyInProgress { active_job_id } => {
                write!(
                    f,
                    "another update job ({active_job_id}) is already in progress"
                )
            }
            Self::Paused => write!(f, "update operation was paused"),
            Self::Cancelled => write!(f, "update operation was cancelled"),
            Self::ManagedReadOnlyInstall { target_dir } => {
                write!(
                    f,
                    "installation directory `{target_dir}` is managed read-only; in-place update is blocked"
                )
            }
            Self::Handoff(msg) => write!(f, "updater restart handoff failed: {msg}"),
            Self::CoreUpdate(err) => write!(f, "core update engine error: {err}"),
            Self::Io(err) => write!(f, "filesystem I/O error: {err}"),
        }
    }
}

impl std::error::Error for UpdaterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CoreUpdate(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for UpdaterError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<UpdateError> for UpdaterError {
    fn from(value: UpdateError) -> Self {
        Self::CoreUpdate(value)
    }
}
