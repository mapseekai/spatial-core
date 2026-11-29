use super::WriteStage;
use crate::control::{ErrorCategory, SpatialError};

/// A failure of input validation, reading, writing, or transaction completion.
///
/// Use [`Self::primary`] to inspect the operation failure when cleanup also
/// failed. A [`Self::CommitOutcomeUnknown`] requires reconciliation before retry.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PostGisError {
    /// Invalid names, options, source CRS, or values.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// An input or target outside the supported contract.
    #[error("unsupported input or target: {0}")]
    Unsupported(String),
    /// The existing table does not match the requested schema.
    #[error("target schema mismatch: {0}")]
    SchemaMismatch(String),
    /// The reader failed. The source chain retains the native error.
    #[error("source failed at record {record}")]
    Source {
        /// One-based record, or zero while opening/planning.
        record: u64,
        /// Original reader error; may contain sensitive source information.
        #[source]
        source: anyhow::Error,
    },
    /// PostgreSQL failure, including its original SQLSTATE.
    #[error("database failed during {stage:?}")]
    Database {
        /// Operation stage.
        stage: WriteStage,
        /// Original database error. Its `code()` provides SQLSTATE when the server supplied it.
        #[source]
        source: tokio_postgres::Error,
    },
    /// Pool acquisition failed.
    #[error("database pool acquisition failed: {0}")]
    Pool(#[source] deadpool_postgres::PoolError),
    /// A record, queue, or record count exceeds the caller's budget.
    #[error("resource limit exceeded: {0}")]
    ResourceLimit(String),
    /// Cooperative cancellation before COMMIT was sent.
    #[error("write cancelled")]
    Cancelled,
    /// A blocking reader panicked or was otherwise lost.
    #[error("source worker failed: {0}")]
    Worker(#[source] tokio::task::JoinError),
    /// COMMIT was sent, but the server's result could not be confirmed.
    #[error("commit outcome unknown: {0}")]
    CommitOutcomeUnknown(#[source] tokio_postgres::Error),
    /// The PostgreSQL client reported an error while sending a cancellation request.
    #[error("could not send PostgreSQL cancellation request")]
    CancelDelivery(#[source] tokio_postgres::Error),
    /// Cancellation delivery or rollback exceeded the cleanup deadline; the connection is discarded.
    #[error("database cleanup timed out")]
    CleanupTimeout,
    /// Cleanup failed after the original failure. The connection was discarded.
    #[error("{primary}; cleanup also failed: {cleanup}")]
    Cleanup {
        /// Original operation failure.
        #[source]
        primary: Box<PostGisError>,
        /// Cancellation/rollback failure.
        cleanup: Box<PostGisError>,
    },
}

/// Result returned by PostGIS operations.
pub type Result<T> = std::result::Result<T, PostGisError>;

impl PostGisError {
    /// The original error, before any cleanup failures were attached.
    pub fn primary(&self) -> &Self {
        match self {
            Self::Cleanup { primary, .. } => primary.primary(),
            other => other,
        }
    }

    pub(crate) fn database(stage: WriteStage, source: tokio_postgres::Error) -> Self {
        Self::Database { stage, source }
    }

    pub(crate) fn source(record: u64, source: impl Into<anyhow::Error>) -> Self {
        let source = source.into();
        if source.is::<Self>() {
            source.downcast::<Self>().expect("error type was checked")
        } else if source.is::<crate::control::Cancelled>() {
            Self::Cancelled
        } else if let Some(error) = source.downcast_ref::<crate::control::InvalidInput>() {
            Self::InvalidInput(error.0.clone())
        } else {
            Self::Source { record, source }
        }
    }

    pub(crate) fn with_cleanup(self, cleanup: Self) -> Self {
        Self::Cleanup {
            primary: Box::new(self),
            cleanup: Box::new(cleanup),
        }
    }
}

impl SpatialError for PostGisError {
    fn category(&self) -> ErrorCategory {
        match self.primary() {
            Self::InvalidInput(_) => ErrorCategory::InvalidInput,
            Self::Unsupported(_) => ErrorCategory::Unsupported,
            Self::SchemaMismatch(_) => ErrorCategory::Conflict,
            Self::ResourceLimit(_) => ErrorCategory::ResourceLimit,
            Self::Cancelled => ErrorCategory::Cancelled,
            Self::CommitOutcomeUnknown(_) => ErrorCategory::UnknownOutcome,
            Self::CancelDelivery(_) | Self::CleanupTimeout => ErrorCategory::Cleanup,
            Self::Source { .. } | Self::Database { .. } | Self::Pool(_) | Self::Worker(_) => {
                ErrorCategory::Execution
            }
            Self::Cleanup { primary, .. } => primary.category(),
        }
    }

    fn has_cleanup_failure(&self) -> bool {
        matches!(
            self,
            Self::Cleanup { .. } | Self::CancelDelivery(_) | Self::CleanupTimeout
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_error_classification_preserves_primary_category_and_cleanup_flags() {
        let invalid = PostGisError::InvalidInput("bad srid".into());
        assert_eq!(invalid.category(), ErrorCategory::InvalidInput);
        assert!(!invalid.is_cancelled());
        assert!(!invalid.is_outcome_unknown());
        assert!(!invalid.has_cleanup_failure());

        let conflict = PostGisError::SchemaMismatch("table exists".into());
        assert_eq!(conflict.category(), ErrorCategory::Conflict);

        let wrapped = PostGisError::Cancelled.with_cleanup(PostGisError::CleanupTimeout);
        assert_eq!(wrapped.category(), ErrorCategory::Cancelled);
        assert!(wrapped.is_cancelled());
        assert!(wrapped.has_cleanup_failure());

        assert_eq!(
            PostGisError::CleanupTimeout.category(),
            ErrorCategory::Cleanup
        );
        assert!(PostGisError::CleanupTimeout.has_cleanup_failure());
    }
}
