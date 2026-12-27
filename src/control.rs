//! Cooperative cancellation and unified error classification across domains.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Domain-independent failure category for upper-layer orchestration and retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorCategory {
    /// Invalid arguments, names, coordinates, or input values.
    InvalidInput,
    /// Unsupported driver, version, data type, or target capability.
    Unsupported,
    /// Existing output, layer, or schema contract conflict.
    Conflict,
    /// Required source or target layer/object was not found.
    NotFound,
    /// Caller-configured record, row, or byte budget was exceeded.
    ResourceLimit,
    /// Cooperative cancellation was observed.
    Cancelled,
    /// Final commit or completion state could not be confirmed; reconcile before retrying.
    UnknownOutcome,
    /// Resource close, rollback, or temporary cleanup failed or timed out.
    Cleanup,
    /// Native engine, I/O, pool, callback, or database execution failure.
    Execution,
}

/// Unified classification interface implemented by domain error types across this crate.
///
/// Use the category for common handling such as cancellation. Domain errors
/// carry additional operation context and expose causes where available through
/// [`std::error::Error::source`].
pub trait SpatialError: std::error::Error + Send + Sync {
    /// Coarse machine-readable failure category derived from the primary error.
    #[must_use]
    fn category(&self) -> ErrorCategory;

    /// Whether the primary failure was cooperative cancellation.
    #[must_use]
    fn is_cancelled(&self) -> bool {
        self.category() == ErrorCategory::Cancelled
    }

    /// Whether the final commit/completion outcome is unknown and requires reconciliation.
    #[must_use]
    fn is_outcome_unknown(&self) -> bool {
        self.category() == ErrorCategory::UnknownOutcome
    }

    /// Whether a close, rollback, or temporary-file cleanup failure was also observed.
    #[must_use]
    fn has_cleanup_failure(&self) -> bool {
        false
    }
}

/// A shared token for requesting cooperative cancellation.
#[derive(Debug, Clone, Default)]
pub struct Cancellation(Arc<CancellationState>);

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: AtomicBool,
    changed: tokio::sync::Notify,
}

/// The operation observed a cooperative cancellation request.
#[derive(Debug, thiserror::Error)]
#[error("processing cancelled")]
pub struct Cancelled;

impl SpatialError for Cancelled {
    fn category(&self) -> ErrorCategory {
        ErrorCategory::Cancelled
    }
}

/// An input or option failed validation before use.
#[derive(Debug, thiserror::Error)]
#[error("invalid processing input: {0}")]
pub struct InvalidInput(pub String);

impl SpatialError for InvalidInput {
    fn category(&self) -> ErrorCategory {
        ErrorCategory::InvalidInput
    }
}

impl Cancellation {
    /// Request cancellation and notify all current waiters.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        self.0.changed.notify_waiters();
    }

    /// Return whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// Wait for cancellation, returning immediately if already requested.
    pub async fn cancelled(&self) {
        let notified = self.0.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.is_cancelled() {
            notified.await;
        }
    }

    /// Check for a cancellation request.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when the token has been cancelled.
    pub fn check(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            return Err(Cancelled);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_is_shared_and_returns_a_typed_error() {
        let cancel = Cancellation::default();
        assert!(cancel.check().is_ok());
        cancel.clone().cancel();
        let error = cancel.check().unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Cancelled);
        assert!(error.is_cancelled());
        assert!(!error.is_outcome_unknown());
        assert!(!error.has_cleanup_failure());
    }

    #[tokio::test]
    async fn cancellation_wakes_waiters_and_is_sticky() {
        let cancel = Cancellation::default();
        let waiter = cancel.clone();
        let task = tokio::spawn(async move { waiter.cancelled().await });
        tokio::task::yield_now().await;
        cancel.cancel();
        task.await.unwrap();
        cancel.cancelled().await;
    }
}
