use super::translate::{Request, execute};
use crate::{
    config::gdal::GdalOptions,
    dataset::Source,
    operation::{Control, Report, Result},
};
use std::{
    fmt,
    path::{Path, PathBuf},
};

/// GDAL utility arguments with native write semantics.
///
/// Arguments contain options and optional layer names, never an executable,
/// input or output filename. Existing outputs may be modified. Input open
/// options belong on [`Source`]; configuration belongs on [`GdalOptions`].
#[derive(Clone)]
#[must_use]
pub struct NativeTranslate {
    source: Source,
    output: PathBuf,
    args: Vec<String>,
    config: GdalOptions,
}

impl fmt::Debug for NativeTranslate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeTranslate")
            .field("source", &self.source)
            .field("argument_count", &self.args.len())
            .finish_non_exhaustive()
    }
}

impl NativeTranslate {
    /// Describe one conversion without opening datasets or parsing native options.
    pub fn new<I, S>(source: impl Into<Source>, output: impl AsRef<Path>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            source: source.into(),
            output: output.as_ref().to_owned(),
            args: args.into_iter().map(Into::into).collect(),
            config: GdalOptions::default(),
        }
    }

    /// Apply thread-local configuration through open, execution and close.
    pub fn gdal_options(mut self, options: GdalOptions) -> Self {
        self.config = options;
        self
    }

    /// Execute synchronously; success includes explicit dataset closure.
    ///
    /// # Errors
    /// See [`Self::run_with`] for validation and execution errors.
    pub fn run(self) -> Result<Report> {
        self.run_with(&mut Control::default())
    }

    /// Execute with borrowed progress and cancellation control.
    ///
    /// # Errors
    /// Returns an error for invalid native options or dataset paths, cancellation,
    /// or a GDAL opening, conversion or close failure.
    pub fn run_with(self, control: &mut Control<'_>) -> Result<Report> {
        execute(
            self.source,
            self.output,
            Request::Native(self.args),
            self.config,
            control,
        )
    }
}

pub(super) use crate::gdal_ext::execution::validate_native_args as validate_args;
