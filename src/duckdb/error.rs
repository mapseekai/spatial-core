use std::backtrace::Backtrace;
use std::error::Error as StdError;
use std::{fmt, io};

use crate::control::{ErrorCategory, SpatialError};

/// A DuckDB failure. Use [`SpatialError`] for classification and [`Self::primary`]
/// for the original failure when rollback or cleanup also failed.
#[must_use]
pub struct Error {
    kind: Kind,
    backtrace: Backtrace,
}

enum Kind {
    InvalidInput(&'static str),
    Unsupported(&'static str),
    Engine {
        stage: &'static str,
        diagnostic: String,
    },
    Cancelled,
    LimitExceeded(&'static str),
    Consumer(Box<dyn StdError + Send + Sync>),
    Io(io::Error),
    ScratchCleanup(io::Error),
    PublishedCleanup(io::Error),
    Cleanup {
        primary: Box<Error>,
        cleanup: io::Error,
    },
    Rollback {
        primary: Box<Error>,
        rollback: Box<Error>,
    },
}

impl Error {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            backtrace: Backtrace::capture(),
        }
    }

    pub(super) fn invalid_input(message: &'static str) -> Self {
        Self::new(Kind::InvalidInput(message))
    }

    pub(super) fn unsupported(message: &'static str) -> Self {
        Self::new(Kind::Unsupported(message))
    }

    pub(super) fn engine(stage: &'static str, error: ::duckdb::Error) -> Self {
        Self::new(Kind::Engine {
            stage,
            diagnostic: error.to_string(),
        })
    }

    pub(super) fn secret() -> Self {
        Self::invalid_input("secret configuration was rejected")
    }

    pub(super) fn cancelled() -> Self {
        Self::new(Kind::Cancelled)
    }

    pub(super) fn limit_exceeded(limit: &'static str) -> Self {
        Self::new(Kind::LimitExceeded(limit))
    }

    pub(super) fn scratch_cleanup(error: io::Error) -> Self {
        Self::new(Kind::ScratchCleanup(error))
    }

    pub(super) fn published_cleanup(error: io::Error) -> Self {
        Self::new(Kind::PublishedCleanup(error))
    }

    pub(super) fn with_cleanup(self, cleanup: io::Error) -> Self {
        Self::new(Kind::Cleanup {
            primary: Box::new(self),
            cleanup,
        })
    }

    pub(super) fn with_rollback(self, rollback: Self) -> Self {
        Self::new(Kind::Rollback {
            primary: Box::new(self),
            rollback: Box::new(rollback),
        })
    }

    /// Report a [`super::Query::for_each_batch`] callback failure.
    /// The cause is available through [`std::error::Error::source`] and is
    /// omitted from this error's Display and Debug output.
    pub fn consumer(cause: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
        Self::new(Kind::Consumer(cause.into()))
    }

    /// Trace captured when this failure was created, if backtraces were enabled.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }

    /// The original error before any cleanup or rollback failure was attached.
    pub fn primary(&self) -> &Self {
        match &self.kind {
            Kind::Cleanup { primary, .. } | Kind::Rollback { primary, .. } => primary.primary(),
            _ => self,
        }
    }

    /// The primary engine operation that failed, if any. Contains no SQL or parameters.
    #[must_use]
    pub fn stage(&self) -> Option<&'static str> {
        match self.primary().kind {
            Kind::Engine { stage, .. } => Some(stage),
            _ => None,
        }
    }

    /// Unredacted primary engine diagnostic. May include SQL, paths, data and
    /// signed URLs. Only expose it to trusted operators. Credential setup
    /// errors never retain the native diagnostic.
    #[must_use]
    pub fn sensitive_diagnostic(&self) -> Option<&str> {
        match &self.primary().kind {
            Kind::Engine { diagnostic, .. } => Some(diagnostic),
            _ => None,
        }
    }

    /// Whether an input or option failed validation.
    #[must_use]
    pub fn is_invalid_input(&self) -> bool {
        self.category() == ErrorCategory::InvalidInput
    }

    /// Whether the requested capability or data type is unsupported.
    #[must_use]
    pub fn is_unsupported(&self) -> bool {
        self.category() == ErrorCategory::Unsupported
    }

    /// Whether an output count or size exceeded its limit.
    #[must_use]
    pub fn is_resource_limit(&self) -> bool {
        self.category() == ErrorCategory::ResourceLimit
    }

    /// Whether the primary failure came from a native DuckDB operation.
    #[must_use]
    pub fn is_engine(&self) -> bool {
        self.stage().is_some()
    }

    /// Whether a filesystem operation failed before cleanup.
    #[must_use]
    pub fn is_io(&self) -> bool {
        matches!(self.primary().kind, Kind::Io(_))
    }

    /// Whether the original failure came from the batch consumer.
    #[must_use]
    pub fn is_consumer(&self) -> bool {
        matches!(self.primary().kind, Kind::Consumer(_))
    }

    /// Whether publishing succeeded but removing the temporary output failed.
    #[must_use]
    pub fn is_published_cleanup(&self) -> bool {
        matches!(self.primary().kind, Kind::PublishedCleanup(_))
    }

    /// Whether the engine closed but its scratch directory could not be removed.
    #[must_use]
    pub fn is_scratch_cleanup(&self) -> bool {
        matches!(self.primary().kind, Kind::ScratchCleanup(_))
    }

    /// Filesystem error from removing temporary output or session scratch space.
    #[must_use]
    pub fn cleanup_error(&self) -> Option<&io::Error> {
        match &self.kind {
            Kind::Cleanup { cleanup, .. }
            | Kind::ScratchCleanup(cleanup)
            | Kind::PublishedCleanup(cleanup) => Some(cleanup),
            Kind::Rollback { primary, .. } => primary.cleanup_error(),
            _ => None,
        }
    }

    /// Failure of source registration rollback, even if subsequent cleanup failed.
    /// Close this session when rollback could not be confirmed.
    #[must_use]
    pub fn rollback_error(&self) -> Option<&Self> {
        match &self.kind {
            Kind::Rollback { rollback, .. } => Some(rollback),
            Kind::Cleanup { primary, .. } => primary.rollback_error(),
            _ => None,
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("message", &format_args!("{self}"))
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            Kind::InvalidInput(message) => write!(f, "invalid DuckDB input: {message}"),
            Kind::Unsupported(message) => write!(f, "unsupported DuckDB data: {message}"),
            Kind::Engine { stage, .. } => write!(f, "DuckDB {stage} failed"),
            Kind::Cancelled => f.write_str("DuckDB operation cancelled"),
            Kind::LimitExceeded(limit) => write!(f, "DuckDB output exceeds {limit}"),
            Kind::Consumer(_) => f.write_str("DuckDB batch consumer failed"),
            Kind::Io(_) => f.write_str("DuckDB filesystem operation failed"),
            Kind::ScratchCleanup(_) => f.write_str("DuckDB session scratch cleanup failed"),
            Kind::PublishedCleanup(_) => {
                f.write_str("DuckDB output was published, but temporary-file cleanup failed")
            }
            Kind::Cleanup { .. } => f.write_str("DuckDB temporary file cleanup failed"),
            Kind::Rollback { .. } => f.write_str(
                "DuckDB source registration rollback failed; session state is unconfirmed",
            ),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match &self.kind {
            Kind::Cleanup { primary, .. } | Kind::Rollback { primary, .. } => {
                Some(primary.as_ref())
            }
            Kind::Io(error) | Kind::ScratchCleanup(error) | Kind::PublishedCleanup(error) => {
                Some(error)
            }
            Kind::Consumer(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::new(Kind::Io(error))
    }
}

impl SpatialError for Error {
    fn category(&self) -> ErrorCategory {
        match &self.kind {
            Kind::InvalidInput(_) => ErrorCategory::InvalidInput,
            Kind::Unsupported(_) => ErrorCategory::Unsupported,
            Kind::Cancelled => ErrorCategory::Cancelled,
            Kind::LimitExceeded(_) => ErrorCategory::ResourceLimit,
            Kind::ScratchCleanup(_) | Kind::PublishedCleanup(_) => ErrorCategory::Cleanup,
            Kind::Engine { .. } | Kind::Consumer(_) | Kind::Io(_) => ErrorCategory::Execution,
            Kind::Cleanup { primary, .. } | Kind::Rollback { primary, .. } => primary.category(),
        }
    }

    fn is_outcome_unknown(&self) -> bool {
        self.rollback_error().is_some()
    }

    fn has_cleanup_failure(&self) -> bool {
        matches!(
            self.kind,
            Kind::ScratchCleanup(_)
                | Kind::PublishedCleanup(_)
                | Kind::Cleanup { .. }
                | Kind::Rollback { .. }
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
        let error = Error::invalid_input("operation failed")
            .with_rollback(Error::invalid_input("rollback failed"))
            .with_cleanup(io::Error::other("cleanup failed"));
        assert_eq!(error.category(), ErrorCategory::InvalidInput);
        assert!(error.is_invalid_input());
        assert!(error.is_outcome_unknown());
        assert!(error.has_cleanup_failure());
        assert_eq!(error.cleanup_error().unwrap().to_string(), "cleanup failed");
        let rollback = error.source().unwrap().downcast_ref::<Error>().unwrap();
        assert!(matches!(rollback.kind, Kind::Rollback { .. }));
        assert!(matches!(
            error.rollback_error().unwrap().kind,
            Kind::InvalidInput("rollback failed")
        ));
        let primary = rollback.source().unwrap().downcast_ref::<Error>().unwrap();
        assert!(std::ptr::eq(primary, error.primary()));
        assert!(matches!(
            primary.kind,
            Kind::InvalidInput("operation failed")
        ));

        let published = Error::published_cleanup(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(!published.is_outcome_unknown());
        assert!(published.has_cleanup_failure());
        assert!(published.is_published_cleanup());
        assert!(!published.is_io());
        assert!(!published.is_scratch_cleanup());
        assert_eq!(published.category(), ErrorCategory::Cleanup);
        assert_eq!(
            published.cleanup_error().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            published
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn consumer_cause_is_typed_and_omitted_from_logs() {
        let error = Error::consumer(io::Error::other("private-token"));
        assert!(error.is_consumer());
        assert!(!error.is_io());
        assert_eq!(error.category(), ErrorCategory::Execution);
        assert!(!error.has_cleanup_failure());
        assert!(!error.is_outcome_unknown());
        assert!(error.stage().is_none());
        assert!(error.sensitive_diagnostic().is_none());
        assert_eq!(error.backtrace().status(), Backtrace::capture().status());
        assert!(!format!("{error} {error:?} {error:#?}").contains("private-token"));
        let cause = error.primary().source().unwrap();
        assert_eq!(
            cause.downcast_ref::<io::Error>().unwrap().to_string(),
            "private-token"
        );
    }

    #[test]
    fn engine_errors_do_not_log_native_sql() {
        let error = Error::engine(
            "query",
            ::duckdb::Error::InvalidParameterName("private-token".into()),
        );
        assert!(!format!("{error:?} {error}").contains("private-token"));
        assert!(error.source().is_none());
        assert_eq!(error.category(), ErrorCategory::Execution);
        assert!(!error.has_cleanup_failure());
        let error = error
            .with_rollback(Error::engine(
                "rollback",
                ::duckdb::Error::InvalidParameterName("private-rollback".into()),
            ))
            .with_cleanup(io::Error::other("private-path"));
        assert!(!format!("{error:#?} {error}").contains("private-"));
        assert!(error.is_engine());
        assert_eq!(error.stage(), Some("query"));
        assert!(
            error
                .sensitive_diagnostic()
                .unwrap()
                .contains("private-token")
        );
        let rollback = error.rollback_error().unwrap();
        assert_eq!(rollback.stage(), Some("rollback"));
        assert!(
            rollback
                .sensitive_diagnostic()
                .unwrap()
                .contains("private-rollback")
        );
        assert!(Error::secret().sensitive_diagnostic().is_none());
    }

    #[test]
    fn cancellation_retains_its_category_when_cleanup_or_rollback_fails() {
        let wrapped = Error::cancelled().with_cleanup(io::Error::other("cleanup failed"));
        assert_eq!(wrapped.category(), ErrorCategory::Cancelled);
        assert!(wrapped.is_cancelled());
        assert!(wrapped.has_cleanup_failure());
        assert!(!wrapped.is_outcome_unknown());
        let rollback = Error::cancelled().with_rollback(Error::invalid_input("rollback failed"));
        assert!(rollback.is_cancelled());
        assert!(rollback.is_outcome_unknown());
        assert!(rollback.has_cleanup_failure());
    }
}
