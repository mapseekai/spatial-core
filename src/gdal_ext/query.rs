//! Read-only execution and shared, borrowed progress control.
use crate::{
    config::gdal::GdalOptions,
    dataset::{Kind, Source},
    gdal_ext::{
        diagnostics::Diagnostics,
        execution::{close, supported_version},
        progress::ProgressCallbackState,
    },
    operation::{Control, Error, ErrorKind, Outcome, Result, Stage},
};
use gdal::Dataset;
use std::ffi::CStr;

pub(crate) fn run<T>(
    source: Source,
    kind: Kind,
    config: GdalOptions,
    control: &mut Control<'_>,
    inspect: impl FnOnce(&Dataset, &mut ProgressCallbackState<'_>) -> Result<T>,
) -> Result<Outcome<T>> {
    supported_version()?;
    source.validate()?;
    control.check()?;
    let diagnostics = Diagnostics::enter();
    let scope = config.enter();
    let mut input = None;
    let result = (|| {
        input = Some(source.open_kind(kind)?);
        invoke(control, |progress| {
            inspect(input.as_ref().expect("opened input"), progress)
        })
    })();
    let (value, mut failure) = match result {
        Ok(value) => (Some(value), None),
        Err(error) => (None, Some(error)),
    };
    close(input, Stage::CloseSource, &mut failure);
    drop(scope);
    let native_failed = diagnostics.failures() != 0;
    let report = diagnostics.take_report();
    if failure.is_none() && native_failed {
        failure = Some(Error::new(
            ErrorKind::Processing,
            Stage::Inspect,
            "GDAL reported a query failure",
        ));
    }
    if let Some(mut error) = failure {
        error.report = report;
        Err(error)
    } else {
        Ok(Outcome::new(value.expect("successful query"), report))
    }
}

pub(crate) fn invoke<T>(
    control: &mut Control<'_>,
    execute: impl FnOnce(&mut ProgressCallbackState<'_>) -> Result<T>,
) -> Result<T> {
    control.check()?;
    let active = control.is_active();
    let mut callback = |progress| control.continue_progress(&progress);
    let mut progress =
        ProgressCallbackState::optional(if active { Some(&mut callback) } else { None });
    let result = execute(&mut progress);
    let value = finish_progress(&progress, result)?;
    if control.is_cancelled() {
        return Err(Error::new(
            ErrorKind::Cancelled,
            Stage::Execute,
            "operation cancelled",
        ));
    }
    Ok(value)
}

pub(crate) fn check_progress(progress: &ProgressCallbackState<'_>) -> Result<()> {
    finish_progress(progress, Ok(()))
}

pub(crate) fn finish_progress<T>(
    progress: &ProgressCallbackState<'_>,
    result: Result<T>,
) -> Result<T> {
    match progress.interruption() {
        Some(kind) => Err(Error::interrupted(kind, result.err())),
        None => result,
    }
}

pub(crate) fn pulse(
    progress: &mut ProgressCallbackState<'_>,
    fraction: f64,
    message: &CStr,
) -> Result<()> {
    if let Some(callback) = progress.native_callback() {
        // SAFETY: callback state and the static message remain live during this synchronous call.
        unsafe { callback(fraction, message.as_ptr(), progress.user_data()) };
    }
    check_progress(progress)
}

pub(crate) fn inspect_error(error: gdal::errors::GdalError) -> Error {
    Error::new(
        ErrorKind::Processing,
        Stage::Inspect,
        "cannot inspect dataset",
    )
    .with_source(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::SpatialError, gdal_ext::execution::record_close, operation::Progress};

    #[test]
    fn interrupted_operation_keeps_inner_close_failures() {
        for kind in [ErrorKind::Cancelled, ErrorKind::CallbackPanicked] {
            let mut callback = |_: &Progress| {
                if kind == ErrorKind::CallbackPanicked {
                    panic!("test callback");
                }
                std::ops::ControlFlow::Break(())
            };
            let mut control = Control::default().on_progress(&mut callback);
            let error = invoke::<()>(&mut control, |progress| {
                let mut failure = pulse(progress, 0.5, c"work").err();
                record_close(
                    Err(gdal::errors::GdalError::BadArgument("close failed".into())),
                    Stage::CloseSource,
                    &mut failure,
                );
                Err(failure.unwrap())
            })
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert!(error.has_cleanup_failure());
            assert_eq!(error.cleanup_errors().len(), 1);
            assert_eq!(error.cleanup_errors()[0].stage, Stage::CloseSource);
        }
    }

    #[test]
    fn cancellation_keeps_the_native_cause_and_both_close_failures() {
        use crate::operation::OutputState;
        use std::error::Error as _;

        let mut callback = |_: &Progress| std::ops::ControlFlow::Break(());
        let mut control = Control::default().on_progress(&mut callback);
        let failure = || gdal::errors::GdalError::BadArgument("native failure".into());
        let mut error = invoke::<()>(&mut control, |progress| {
            assert!(pulse(progress, 0.5, c"work").is_err());
            let mut native = Error::native(Stage::Execute, failure());
            native.output_state = OutputState::MayHaveChanged;
            native.report.diagnostics_truncated = true;
            let mut inner = Some(native);
            record_close(Err(failure()), Stage::CloseOutput, &mut inner);
            Err(inner.unwrap())
        })
        .err();
        record_close(Err(failure()), Stage::CloseSource, &mut error);
        let error = error.unwrap();
        assert!(error.is_cancelled());
        assert!(error.source().unwrap().is::<gdal::errors::GdalError>());
        assert_eq!(error.output_state(), OutputState::MayHaveChanged);
        assert!(error.diagnostics_truncated());
        assert_eq!(error.cleanup_errors().len(), 2);
        assert_eq!(error.cleanup_errors()[0].stage, Stage::CloseOutput);
        assert_eq!(error.cleanup_errors()[1].stage, Stage::CloseSource);
    }
}
