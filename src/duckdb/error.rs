use crate::control::{ErrorCategory, SpatialError};
use std::{fmt, io};

/// Errors from the optional DuckDB backend.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The source, destination or operation options failed validation.
    InvalidInput(&'static str),
    /// The data or requested operation falls outside the supported contract.
    Unsupported(&'static str),
    /// The engine failed during the given stage. Native diagnostics have restricted access.
    Engine {
        /// The operation step that reported the native failure.
        stage: &'static str,
        /// Intentionally redacted from Display and Debug.
        diagnostic: Diagnostic,
    },
    /// The operation observed a cooperative cancellation request.
    Cancelled,
    /// The result exceeded a configured resource limit.
    LimitExceeded(&'static str),
    /// The Arrow batch consumer returned an error.
    Consumer(Box<dyn std::error::Error + Send + Sync>),
    /// A filesystem operation failed.
    Io(io::Error),
    /// The destination was published, but deleting temporary files failed.
    PublishedCleanup(io::Error),
    /// Output cleanup failed after an operation error.
    Cleanup {
        /// The operation error, if cleanup followed a failed operation.
        primary: Box<Error>,
        /// The error from removing the temporary output.
        cleanup: io::Error,
    },
    /// Source registration failed and rollback could not be confirmed.
    Rollback {
        /// The original registration error.
        primary: Box<Error>,
        /// The error reported by the rollback attempt.
        rollback: Box<Error>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => write!(f, "invalid DuckDB input: {message}"),
            Self::Unsupported(message) => write!(f, "unsupported DuckDB data: {message}"),
            Self::Engine { stage, .. } => write!(f, "DuckDB {stage} failed"),
            Self::Cancelled => f.write_str("DuckDB operation cancelled"),
            Self::LimitExceeded(limit) => write!(f, "DuckDB output exceeds {limit}"),
            Self::Consumer(_) => f.write_str("DuckDB batch consumer failed"),
            Self::Io(error) => write!(f, "DuckDB filesystem operation failed: {error}"),
            Self::PublishedCleanup(error) => write!(
                f,
                "DuckDB output was published, but temporary-file cleanup failed: {error}"
            ),
            Self::Cleanup { cleanup, .. } => {
                write!(f, "DuckDB temporary output cleanup failed: {cleanup}")
            }
            Self::Rollback { .. } => f.write_str(
                "DuckDB source registration rollback failed; session state is unconfirmed",
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cleanup { primary, .. } | Self::Rollback { primary, .. } => {
                Some(primary.as_ref())
            }
            Self::Io(error) | Self::PublishedCleanup(error) => Some(error),
            Self::Consumer(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Native diagnostics may include SQL, data, paths and signed URLs.
/// Only expose them to a trusted operator; normal error formatting redacts them.
pub struct Diagnostic(String);

impl fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Error {
    pub(crate) fn engine(stage: &'static str, error: ::duckdb::Error) -> Self {
        Self::Engine {
            stage,
            diagnostic: Diagnostic(error.to_string()),
        }
    }

    /// The original error, before any cleanup or rollback failure was attached.
    pub fn primary(&self) -> &Self {
        match self {
            Self::Cleanup { primary, .. } | Self::Rollback { primary, .. } => primary.primary(),
            other => other,
        }
    }

    /// Unredacted engine diagnostics, which may contain sensitive input.
    /// Credential setup errors never retain the native diagnostic.
    pub fn sensitive_diagnostic(&self) -> Option<&str> {
        match self {
            Self::Engine { diagnostic, .. } => Some(&diagnostic.0),
            Self::Cleanup { primary, .. } => primary.sensitive_diagnostic(),
            Self::Rollback { primary, .. } => primary.sensitive_diagnostic(),
            _ => None,
        }
    }

    pub(crate) fn secret() -> Self {
        Self::InvalidInput("secret configuration was rejected")
    }
}

impl SpatialError for Error {
    fn category(&self) -> ErrorCategory {
        match self.primary() {
            Self::InvalidInput(_) => ErrorCategory::InvalidInput,
            Self::Unsupported(_) => ErrorCategory::Unsupported,
            Self::Cancelled => ErrorCategory::Cancelled,
            Self::LimitExceeded(_) => ErrorCategory::ResourceLimit,
            Self::PublishedCleanup(_) => ErrorCategory::Cleanup,
            Self::Engine { .. } | Self::Consumer(_) | Self::Io(_) => ErrorCategory::Execution,
            Self::Cleanup { primary, .. } | Self::Rollback { primary, .. } => primary.category(),
        }
    }

    fn has_cleanup_failure(&self) -> bool {
        matches!(
            self,
            Self::PublishedCleanup(_) | Self::Cleanup { .. } | Self::Rollback { .. }
        )
    }
}

/// Result returned by the optional DuckDB backend.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_errors_expose_primary_causes_through_the_standard_chain() {
        use std::error::Error as _;

        let error = Error::Cleanup {
            primary: Box::new(Error::Rollback {
                primary: Box::new(Error::InvalidInput("operation failed")),
                rollback: Box::new(Error::InvalidInput("rollback failed")),
            }),
            cleanup: io::Error::other("cleanup failed"),
        };
        let rollback = error.source().unwrap();
        assert!(matches!(
            rollback.downcast_ref::<Error>(),
            Some(Error::Rollback { .. })
        ));
        assert!(matches!(
            rollback
                .source()
                .and_then(|cause| cause.downcast_ref::<Error>()),
            Some(Error::InvalidInput("operation failed"))
        ));

        let published = Error::PublishedCleanup(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(
            published
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn engine_errors_do_not_log_native_sql() {
        let error = Error::engine(
            "query",
            ::duckdb::Error::InvalidParameterName("private-token".into()),
        );
        assert!(!format!("{error:?} {error}").contains("private-token"));
        assert!(
            error
                .sensitive_diagnostic()
                .unwrap()
                .contains("private-token")
        );
        assert_eq!(error.category(), ErrorCategory::Execution);
        assert!(!error.has_cleanup_failure());
        assert!(Error::secret().sensitive_diagnostic().is_none());
        let wrapped = Error::Cleanup {
            primary: Box::new(Error::Cancelled),
            cleanup: io::Error::other("cleanup failed"),
        };
        assert_eq!(wrapped.category(), ErrorCategory::Cancelled);
        assert!(wrapped.is_cancelled());
        assert!(wrapped.has_cleanup_failure());
    }
}
