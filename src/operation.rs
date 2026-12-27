//! Control, diagnostics and completion contracts for synchronous GDAL operations.
//!
//! Use [`Error::output_state`] to determine whether a failed operation may
//! have changed its destination, and [`Error::cleanup_errors`] to inspect
//! secondary close failures. Inspect the error before retrying an update.
//! For handling across backends, use [`crate::control::SpatialError`].
//! For GDAL-specific decisions, combine [`Error::stage`] with predicates such
//! as [`Error::is_unsupported`] or [`Error::is_callback_panicked`].

use crate::control::{Cancellation, ErrorCategory, SpatialError};
use std::{backtrace::Backtrace, fmt, ops::ControlFlow};

/// Native progress is advisory; only a successful operation return confirms closure.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    /// Native completion fraction, normalized to `[0, 1]`.
    pub fraction: f64,
    /// Native progress message. It may be empty.
    pub message: String,
}

pub(crate) type ProgressCallback<'a> = dyn FnMut(&Progress) -> ControlFlow<()> + Send + 'a;

/// Borrowed control for one synchronous operation.
///
/// Callbacks may run on GDAL worker threads, but are invoked serially. They can
/// borrow stack values and must not depend on the identity of the calling thread.
#[derive(Default)]
#[must_use]
pub struct Control<'a> {
    cancellation: Option<&'a Cancellation>,
    callback: Option<&'a mut ProgressCallback<'a>>,
}

impl fmt::Debug for Control<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Control")
            .field("cancellation", &self.cancellation.is_some())
            .field("callback", &self.callback.is_some())
            .finish()
    }
}

impl<'a> Control<'a> {
    /// Observe a shared cooperative cancellation token.
    pub fn cancellation(mut self, cancellation: &'a Cancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Observe progress or request cancellation with `ControlFlow::Break(())`.
    pub fn on_progress(mut self, callback: &'a mut ProgressCallback<'a>) -> Self {
        self.callback = Some(callback);
        self
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancellation.is_some_and(Cancellation::is_cancelled)
    }

    pub(crate) fn continue_progress(&mut self, progress: &Progress) -> bool {
        !self.is_cancelled()
            && self
                .callback
                .as_mut()
                .is_none_or(|callback| callback(progress).is_continue())
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::new(
                ErrorKind::Cancelled,
                Stage::Prepare,
                "operation cancelled",
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.callback.is_some() || self.cancellation.is_some()
    }
}

impl<'a> From<&'a Cancellation> for Control<'a> {
    fn from(cancellation: &'a Cancellation) -> Self {
        Self::default().cancellation(cancellation)
    }
}

/// The origin of a native diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Severity {
    /// Driver warning; the operation may still succeed.
    Warning,
    /// Native failure; its effect depends on the selected error policy.
    Failure,
    /// Native fatal error.
    Fatal,
}

/// A bounded copy of a native diagnostic. Messages may contain input data or paths.
#[derive(Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Native severity.
    pub severity: Severity,
    /// CPL error number.
    pub number: i32,
    /// Native text; intentionally omitted from Debug output.
    pub message: String,
    /// Whether the native message exceeded the retained size.
    pub truncated: bool,
}

impl fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Diagnostic")
            .field("severity", &self.severity)
            .field("number", &self.number)
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

/// Successful completion of the selected policy, including explicit output close.
///
/// This is not a promise of lossless conversion or an exact feature count. In
/// skip-failures/native mode inspect diagnostics before publishing the output.
#[derive(Debug, Default)]
#[must_use]
pub struct Report {
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) diagnostics_truncated: bool,
}

impl Report {
    /// Retained warnings and failures, in observed order.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Whether diagnostic entries or message bytes were discarded.
    #[must_use]
    pub fn diagnostics_truncated(&self) -> bool {
        self.diagnostics_truncated
    }
}

/// A recoverable category, independent of GDAL's diagnostic wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    /// Invalid or conflicting arguments.
    InvalidArgument,
    /// Unsupported driver, version, or combination.
    Unsupported,
    /// The output dataset or a companion file already exists.
    OutputExists,
    /// A target layer already exists.
    LayerExists,
    /// A required source or target layer is absent.
    LayerNotFound,
    /// Dataset open failed.
    Open,
    /// Native conversion failed.
    Translate,
    /// Native raster processing failed.
    Processing,
    /// A dataset could not be closed successfully.
    Close,
    /// Cancellation was observed by the execution path.
    Cancelled,
    /// A user progress callback panicked.
    CallbackPanicked,
}

/// Stage associated with a failure or cleanup error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// Argument validation, driver/CRS checks and native option parsing.
    Prepare,
    /// Opening the source.
    OpenSource,
    /// Inspecting input and target metadata.
    Inspect,
    /// Opening an existing target for update; this may modify it.
    OpenOutput,
    /// Calling the native utility.
    Execute,
    /// Closing the output.
    CloseOutput,
    /// Closing the input.
    CloseSource,
}

/// Conservative output state; never infer rollback from an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum OutputState {
    /// No potentially writing target operation was entered.
    #[default]
    NotModified,
    /// An operation which may have changed the output was entered.
    MayHaveChanged,
}

/// A separate cleanup failure which did not replace the primary failure.
#[derive(thiserror::Error)]
#[error("dataset cleanup failed during {stage:?}")]
pub struct CleanupError {
    /// Which dataset was being closed.
    pub stage: Stage,
    #[source]
    pub(crate) source: gdal::errors::GdalError,
}

impl fmt::Debug for CleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CleanupError")
            .field("stage", &self.stage)
            .finish_non_exhaustive()
    }
}

/// Operation failure with diagnostics and separately retained cleanup errors.
#[must_use]
#[derive(thiserror::Error)]
#[error("{kind:?} during {stage:?}: {message}")]
pub struct Error {
    kind: ErrorKind,
    stage: Stage,
    backtrace: Box<Backtrace>,
    message: String,
    #[source]
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
    pub(crate) report: Report,
    pub(crate) cleanup: Vec<CleanupError>,
    pub(crate) output_state: OutputState,
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("kind", &self.kind)
            .field("stage", &self.stage)
            .field("output_state", &self.output_state)
            .field("diagnostics", &self.report.diagnostics.len())
            .field("cleanup_errors", &self.cleanup.len())
            .finish_non_exhaustive()
    }
}

impl Error {
    pub(crate) fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Trace at the original failure site, when enabled by the Rust runtime.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }

    /// Whether arguments were invalid or conflicting.
    #[must_use]
    pub fn is_invalid_argument(&self) -> bool {
        self.kind == ErrorKind::InvalidArgument
    }

    /// Whether the driver, version or requested combination is unsupported.
    #[must_use]
    pub fn is_unsupported(&self) -> bool {
        self.kind == ErrorKind::Unsupported
    }

    /// Whether an existing dataset or companion file prevented creation.
    #[must_use]
    pub fn output_exists(&self) -> bool {
        self.kind == ErrorKind::OutputExists
    }

    /// Whether a conflicting target layer already exists.
    #[must_use]
    pub fn layer_exists(&self) -> bool {
        self.kind == ErrorKind::LayerExists
    }

    /// Whether a required layer was missing.
    #[must_use]
    pub fn is_layer_not_found(&self) -> bool {
        self.kind == ErrorKind::LayerNotFound
    }

    /// Whether the dataset could not be opened.
    #[must_use]
    pub fn is_open_failure(&self) -> bool {
        self.kind == ErrorKind::Open
    }

    /// Whether the native conversion failed.
    #[must_use]
    pub fn is_translation_failure(&self) -> bool {
        self.kind == ErrorKind::Translate
    }

    /// Whether a native processing or inspection step failed.
    #[must_use]
    pub fn is_processing(&self) -> bool {
        self.kind == ErrorKind::Processing
    }

    /// Whether closing a dataset was the primary failure.
    #[must_use]
    pub fn is_close_failure(&self) -> bool {
        self.kind == ErrorKind::Close
    }

    /// Whether a panic in the progress callback interrupted the operation.
    #[must_use]
    pub fn is_callback_panicked(&self) -> bool {
        self.kind == ErrorKind::CallbackPanicked
    }
    /// Stage of the primary failure.
    pub fn stage(&self) -> Stage {
        self.stage
    }
    /// Whether the output may already have changed.
    #[must_use]
    pub fn output_state(&self) -> OutputState {
        self.output_state
    }
    /// Retained native diagnostics, including cleanup diagnostics.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        self.report.diagnostics()
    }
    /// Whether any native diagnostic text or entries were truncated.
    #[must_use]
    pub fn diagnostics_truncated(&self) -> bool {
        self.report.diagnostics_truncated()
    }
    /// Output and input close errors, with their origins.
    pub fn cleanup_errors(&self) -> &[CleanupError] {
        &self.cleanup
    }

    pub(crate) fn new(kind: ErrorKind, stage: Stage, message: impl Into<String>) -> Self {
        Self {
            kind,
            stage,
            backtrace: Box::new(Backtrace::capture()),
            message: message.into(),
            source: None,
            report: Report::default(),
            cleanup: Vec::new(),
            output_state: OutputState::NotModified,
        }
    }

    pub(crate) fn interrupted(kind: ErrorKind, previous: Option<Self>) -> Self {
        const MESSAGE: &str = "operation interrupted by progress control";
        match previous {
            Some(error) if error.kind == kind => error,
            Some(error) => Self {
                kind,
                stage: Stage::Execute,
                message: MESSAGE.into(),
                ..error
            },
            None => Self::new(kind, Stage::Execute, MESSAGE),
        }
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidArgument, Stage::Prepare, message)
    }

    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, Stage::Prepare, message)
    }

    pub(crate) fn with_source(
        mut self,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        self.source = Some(Box::new(source));
        self
    }

    pub(crate) fn native(stage: Stage, source: gdal::errors::GdalError) -> Self {
        let kind = match stage {
            Stage::OpenSource | Stage::OpenOutput => ErrorKind::Open,
            Stage::CloseSource | Stage::CloseOutput => ErrorKind::Close,
            Stage::Prepare | Stage::Inspect => ErrorKind::InvalidArgument,
            Stage::Execute => ErrorKind::Translate,
        };
        Self::new(
            kind,
            stage,
            "GDAL operation failed; inspect source and diagnostics",
        )
        .with_source(source)
    }
}

impl SpatialError for Error {
    fn category(&self) -> ErrorCategory {
        match self.kind() {
            ErrorKind::InvalidArgument => ErrorCategory::InvalidInput,
            ErrorKind::Unsupported => ErrorCategory::Unsupported,
            ErrorKind::OutputExists | ErrorKind::LayerExists => ErrorCategory::Conflict,
            ErrorKind::LayerNotFound => ErrorCategory::NotFound,
            ErrorKind::Cancelled => ErrorCategory::Cancelled,
            ErrorKind::Close => ErrorCategory::Cleanup,
            ErrorKind::Open
            | ErrorKind::Translate
            | ErrorKind::Processing
            | ErrorKind::CallbackPanicked => ErrorCategory::Execution,
        }
    }

    fn has_cleanup_failure(&self) -> bool {
        !self.cleanup.is_empty() || self.kind == ErrorKind::Close
    }
}

/// Result of a synchronous GDAL operation.
pub type Result<T> = std::result::Result<T, Error>;

/// An owned query result and its bounded execution diagnostics.
#[derive(Debug)]
#[must_use]
pub struct Outcome<T> {
    value: T,
    report: Report,
}
impl<T> Outcome<T> {
    pub(crate) fn new(value: T, report: Report) -> Self {
        Self { value, report }
    }
    /// Inspect the value after every native handle has been closed.
    pub fn value(&self) -> &T {
        &self.value
    }
    /// Inspect retained warnings and native diagnostics.
    pub fn report(&self) -> &Report {
        &self.report
    }
    /// Take ownership of the value and diagnostics.
    pub fn into_parts(self) -> (T, Report) {
        (self.value, self.report)
    }
}

/// Whether inspection may scan the complete source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScanMode {
    /// Use a fast driver result; report unavailable rather than forcing a scan.
    #[default]
    Fast,
    /// Allow a complete scan to compute the result.
    Exact,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_error_and_control_follow_unified_contracts() {
        let token = Cancellation::default();
        let control = Control::from(&token);
        assert!(control.check().is_ok());
        token.cancel();
        let err = control.check().unwrap_err();
        assert_eq!(err.category(), ErrorCategory::Cancelled);
        assert!(err.is_cancelled());
        assert!(!err.is_outcome_unknown());
        assert!(!err.has_cleanup_failure());

        let conflict = Error::new(ErrorKind::OutputExists, Stage::Prepare, "exists");
        assert_eq!(conflict.category(), ErrorCategory::Conflict);

        let close = Error::new(ErrorKind::Close, Stage::CloseOutput, "close failed");
        assert_eq!(close.category(), ErrorCategory::Cleanup);
        assert!(close.has_cleanup_failure());
    }
}
