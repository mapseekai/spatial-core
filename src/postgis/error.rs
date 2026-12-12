use super::WriteStage;
use crate::control::{Cancelled, ErrorCategory, InvalidInput, SpatialError};
use crate::operation;
use std::{backtrace::Backtrace, error::Error, fmt};

/// A failure of input validation, reading, writing, or transaction completion.
///
/// Use [`SpatialError`] for retry decisions and [`Self::cleanup_error`] to
/// inspect a secondary failure. If [`SpatialError::is_outcome_unknown`]
/// returns true, reconcile the target before retrying. Raw causes available
/// through [`Error::source`] may contain sensitive diagnostics.
#[must_use]
pub struct PostGisError {
    inner: Box<Inner>,
}

struct Inner {
    kind: Kind,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum Kind {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("unsupported input or target: {0}")]
    Unsupported(String),
    #[error("target schema mismatch: {0}")]
    SchemaMismatch(String),
    #[error("source failed at record {record}")]
    Source { record: u64, source: anyhow::Error },
    #[error("database failed during {stage:?}")]
    Database {
        stage: WriteStage,
        source: tokio_postgres::Error,
    },
    #[error("database pool acquisition failed")]
    Pool(#[source] deadpool_postgres::PoolError),
    #[error("resource limit exceeded: {0}")]
    ResourceLimit(String),
    #[error("write cancelled")]
    Cancelled,
    #[error("source worker failed")]
    Worker(#[source] tokio::task::JoinError),
    #[error("commit outcome unknown")]
    CommitOutcomeUnknown(#[source] tokio_postgres::Error),
    #[error("could not send PostgreSQL cancellation request")]
    CancelDelivery(#[source] tokio_postgres::Error),
    #[error("database cleanup timed out")]
    CleanupTimeout,
    #[error("{primary}; cleanup also failed: {cleanup}")]
    Cleanup {
        #[source]
        primary: PostGisError,
        cleanup: PostGisError,
    },
}

/// Result returned by PostGIS operations.
pub type Result<T> = std::result::Result<T, PostGisError>;

impl PostGisError {
    fn new(kind: Kind) -> Self {
        Self {
            inner: Box::new(Inner {
                kind,
                backtrace: Backtrace::capture(),
            }),
        }
    }

    /// Backtrace captured when this error was created, if enabled.
    pub fn backtrace(&self) -> &Backtrace {
        &self.inner.backtrace
    }

    /// The original operation failure, before any cleanup failures were attached.
    pub fn primary(&self) -> &Self {
        match &self.inner.kind {
            Kind::Cleanup { primary, .. } => primary.primary(),
            _ => self,
        }
    }

    /// The last attached cleanup failure. Earlier wrappers remain in [`Error::source`].
    #[must_use]
    pub fn cleanup_error(&self) -> Option<&Self> {
        match &self.inner.kind {
            Kind::Cleanup { cleanup, .. } => Some(cleanup),
            _ => None,
        }
    }

    /// One-based feature or tile number, zero for source setup, or none for other failures.
    #[must_use]
    pub fn record(&self) -> Option<u64> {
        match &self.primary().inner.kind {
            Kind::Source { record, .. } => Some(*record),
            _ => None,
        }
    }

    /// Stage of a PostgreSQL failure, including an unconfirmed commit.
    #[must_use]
    pub fn stage(&self) -> Option<WriteStage> {
        match &self.primary().inner.kind {
            Kind::Database { stage, .. } => Some(*stage),
            Kind::CommitOutcomeUnknown(_) => Some(WriteStage::Committing),
            _ => None,
        }
    }

    /// SQLSTATE of the primary failure when PostgreSQL supplied one.
    #[must_use]
    pub fn sqlstate(&self) -> Option<&str> {
        let source = match &self.primary().inner.kind {
            Kind::Database { source, .. }
            | Kind::Pool(deadpool_postgres::PoolError::Backend(source))
            | Kind::Pool(deadpool_postgres::PoolError::PostCreateHook(
                deadpool_postgres::HookError::Backend(source),
            ))
            | Kind::CommitOutcomeUnknown(source)
            | Kind::CancelDelivery(source) => source,
            _ => return None,
        };
        source.code().map(|code| code.code())
    }

    /// Whether the input, options, or identifiers failed validation.
    #[must_use]
    pub fn is_invalid_input(&self) -> bool {
        self.category() == ErrorCategory::InvalidInput
    }

    /// Whether the input or target requires an unsupported capability.
    #[must_use]
    pub fn is_unsupported(&self) -> bool {
        self.category() == ErrorCategory::Unsupported
    }

    /// Whether the target differs from the requested schema or write contract.
    #[must_use]
    pub fn is_schema_mismatch(&self) -> bool {
        matches!(self.primary().inner.kind, Kind::SchemaMismatch(_))
    }

    /// Whether the reader failed to open, plan, or read input.
    #[must_use]
    pub fn is_source(&self) -> bool {
        self.record().is_some()
    }

    /// Whether a database command failed with a known transaction outcome.
    #[must_use]
    pub fn is_database(&self) -> bool {
        matches!(self.primary().inner.kind, Kind::Database { .. })
    }

    /// Whether acquisition of a pooled connection failed.
    #[must_use]
    pub fn is_pool(&self) -> bool {
        matches!(self.primary().inner.kind, Kind::Pool(_))
    }

    /// Whether a record, queue, or count exceeded the caller's budget.
    #[must_use]
    pub fn is_resource_limit(&self) -> bool {
        self.category() == ErrorCategory::ResourceLimit
    }

    /// Whether the blocking reader failed to join.
    #[must_use]
    pub fn is_worker(&self) -> bool {
        matches!(self.primary().inner.kind, Kind::Worker(_))
    }

    /// Whether sending the PostgreSQL cancellation request failed.
    #[must_use]
    pub fn is_cancel_delivery(&self) -> bool {
        matches!(self.primary().inner.kind, Kind::CancelDelivery(_))
    }

    /// Whether cancellation delivery or rollback exceeded the cleanup deadline.
    #[must_use]
    pub fn is_cleanup_timeout(&self) -> bool {
        matches!(self.primary().inner.kind, Kind::CleanupTimeout)
    }

    pub(super) fn invalid_input(message: String) -> Self {
        Self::new(Kind::InvalidInput(message))
    }

    pub(super) fn unsupported(message: String) -> Self {
        Self::new(Kind::Unsupported(message))
    }

    pub(super) fn schema_mismatch(message: String) -> Self {
        Self::new(Kind::SchemaMismatch(message))
    }

    pub(super) fn database(stage: WriteStage, source: tokio_postgres::Error) -> Self {
        Self::new(Kind::Database { stage, source })
    }

    pub(super) fn pool(source: deadpool_postgres::PoolError) -> Self {
        Self::new(Kind::Pool(source))
    }

    pub(super) fn resource_limit(message: String) -> Self {
        Self::new(Kind::ResourceLimit(message))
    }

    pub(super) fn cancelled() -> Self {
        Self::new(Kind::Cancelled)
    }

    pub(super) fn worker(source: tokio::task::JoinError) -> Self {
        Self::new(Kind::Worker(source))
    }

    pub(super) fn commit_outcome_unknown(source: tokio_postgres::Error) -> Self {
        Self::new(Kind::CommitOutcomeUnknown(source))
    }

    pub(super) fn cancel_delivery(source: tokio_postgres::Error) -> Self {
        Self::new(Kind::CancelDelivery(source))
    }

    pub(super) fn cleanup_timeout() -> Self {
        Self::new(Kind::CleanupTimeout)
    }

    pub(super) fn from_source(record: u64, source: impl Into<anyhow::Error>) -> Self {
        match source.into().downcast::<Self>() {
            Ok(error) => error,
            Err(source) => Self::new(Kind::Source { record, source }),
        }
    }

    pub(super) fn with_cleanup(self, cleanup: Self) -> Self {
        Self::new(Kind::Cleanup {
            primary: self,
            cleanup,
        })
    }
}

impl fmt::Display for PostGisError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.inner.kind, formatter)
    }
}

impl fmt::Debug for PostGisError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PostGisError")
            .field("category", &self.category())
            .field("record", &self.record())
            .field("stage", &self.stage())
            .field("cleanup_error", &self.cleanup_error())
            .finish_non_exhaustive()
    }
}

impl Error for PostGisError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.inner.kind.source()
    }
}

impl SpatialError for PostGisError {
    fn category(&self) -> ErrorCategory {
        match &self.inner.kind {
            Kind::InvalidInput(_) => ErrorCategory::InvalidInput,
            Kind::Unsupported(_) => ErrorCategory::Unsupported,
            Kind::SchemaMismatch(_) => ErrorCategory::Conflict,
            Kind::ResourceLimit(_) => ErrorCategory::ResourceLimit,
            Kind::Cancelled => ErrorCategory::Cancelled,
            Kind::CommitOutcomeUnknown(_) => ErrorCategory::UnknownOutcome,
            Kind::CancelDelivery(_) | Kind::CleanupTimeout => ErrorCategory::Cleanup,
            Kind::Source { source, .. } if source.is::<Cancelled>() => ErrorCategory::Cancelled,
            Kind::Source { source, .. } if source.is::<InvalidInput>() => {
                ErrorCategory::InvalidInput
            }
            Kind::Source { source, .. } => source
                .downcast_ref::<operation::Error>()
                .map_or(ErrorCategory::Execution, SpatialError::category),
            Kind::Database { .. } | Kind::Pool(_) | Kind::Worker(_) => ErrorCategory::Execution,
            Kind::Cleanup { primary, .. } => primary.category(),
        }
    }

    fn has_cleanup_failure(&self) -> bool {
        match &self.inner.kind {
            Kind::Cleanup { .. } | Kind::CancelDelivery(_) | Kind::CleanupTimeout => true,
            Kind::Source { source, .. } => source
                .downcast_ref::<operation::Error>()
                .is_some_and(SpatialError::has_cleanup_failure),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_errors_preserve_domain_classification_and_record() {
        let domain = PostGisError::from_source(7, PostGisError::schema_mismatch("type".into()));
        assert!(domain.is_schema_mismatch());
        assert_eq!(domain.category(), ErrorCategory::Conflict);
        assert!(!domain.is_source());
        let cancelled = PostGisError::from_source(7, Cancelled);
        assert!(cancelled.is_cancelled());
        assert!(
            cancelled
                .source()
                .is_some_and(|cause| cause.is::<Cancelled>())
        );
        let invalid = PostGisError::from_source(7, InvalidInput("bad".into()));
        assert!(invalid.is_invalid_input());
        assert_eq!(invalid.category(), ErrorCategory::InvalidInput);
        let error = PostGisError::from_source(7, std::io::Error::other("private-reader-path"));
        assert_eq!(error.record(), Some(7));
        assert!(error.is_source());
        assert!(
            error
                .source()
                .is_some_and(|cause| cause.is::<std::io::Error>())
        );
        let trace = std::ptr::from_ref(error.backtrace());
        let wrapped = error.with_cleanup(PostGisError::cleanup_timeout());
        assert_eq!(wrapped.record(), Some(7));
        assert_eq!(wrapped.stage(), None);
        assert_eq!(wrapped.sqlstate(), None);
        assert_eq!(wrapped.category(), ErrorCategory::Execution);
        assert_eq!(std::ptr::from_ref(wrapped.primary().backtrace()), trace);
        assert_eq!(wrapped.backtrace().status(), Backtrace::capture().status());
        assert!(
            wrapped
                .source()
                .is_some_and(|cause| cause.is::<PostGisError>())
        );
        assert!(
            wrapped
                .primary()
                .source()
                .is_some_and(|cause| cause.is::<std::io::Error>())
        );
        assert!(!format!("{wrapped} {wrapped:?} {wrapped:#?}").contains("private-reader-path"));
    }

    #[test]
    fn spatial_error_classification_preserves_primary_category_and_cleanup_flags() {
        let invalid = PostGisError::invalid_input("bad srid".into());
        assert_eq!(invalid.category(), ErrorCategory::InvalidInput);
        assert!(!invalid.is_cancelled());
        assert!(!invalid.is_outcome_unknown());
        assert!(!invalid.has_cleanup_failure());
        assert!(invalid.cleanup_error().is_none());

        let conflict = PostGisError::schema_mismatch("table exists".into());
        assert_eq!(conflict.category(), ErrorCategory::Conflict);

        let wrapped = PostGisError::cancelled().with_cleanup(PostGisError::cleanup_timeout());
        assert_eq!(wrapped.category(), ErrorCategory::Cancelled);
        assert!(wrapped.is_cancelled());
        assert!(wrapped.has_cleanup_failure());
        assert!(!wrapped.primary().has_cleanup_failure());
        let cleanup = wrapped
            .cleanup_error()
            .expect("timeout is a separate failure");
        assert!(cleanup.is_cleanup_timeout());
        assert_eq!(cleanup.category(), ErrorCategory::Cleanup);
        assert!(cleanup.has_cleanup_failure());

        let nested = wrapped.with_cleanup(PostGisError::pool(deadpool_postgres::PoolError::Closed));
        assert!(nested.is_cancelled());
        assert!(nested.primary().is_cancelled());
        let last = nested.cleanup_error().expect("last failure");
        assert!(last.is_pool());
        assert!(
            last.source()
                .is_some_and(|cause| cause.is::<deadpool_postgres::PoolError>())
        );
        let previous = nested
            .source()
            .and_then(|cause| cause.downcast_ref::<PostGisError>())
            .expect("previous cleanup wrapper");
        assert!(
            previous
                .cleanup_error()
                .is_some_and(PostGisError::is_cleanup_timeout)
        );
    }
}
