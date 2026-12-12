use super::{
    maintenance::{Action, Maintenance},
    storage::OverviewStorage,
};
use crate::{
    config::gdal::GdalOptions,
    dataset::Source,
    operation::{Control, Report, Result},
    raster::Resampling,
};

macro_rules! common {
    () => {
        /// Select Internal or External storage; default External.
        pub fn storage(mut self, storage: OverviewStorage) -> Self {
            self.options.storage = storage;
            self
        }
        /// Scope GDAL configuration through target close.
        pub fn gdal_options(mut self, options: GdalOptions) -> Self {
            self.options.config = options;
            self
        }
    };
}
macro_rules! sampling {
    () => {
        /// Select decimation factors greater than one.
        pub fn levels(mut self, levels: impl IntoIterator<Item = u32>) -> Self {
            self.options.levels = levels.into_iter().collect();
            self
        }
        /// Select all one-based bands explicitly; partial sets are refused.
        pub fn bands(mut self, bands: impl IntoIterator<Item = usize>) -> Self {
            self.options.bands = bands.into_iter().collect();
            self
        }
        /// Select native overview resampling.
        pub fn resampling(mut self, value: Resampling) -> Self {
            self.options.resampling = value;
            self
        }
    };
}
/// Create/rebuild explicitly selected levels. Existing overview files may change.
#[derive(Debug, Clone)]
#[must_use]
pub struct BuildOverviews {
    options: Maintenance,
}
impl BuildOverviews {
    /// Describe the existing target to maintain.
    pub fn new(target: impl Into<Source>) -> Self {
        Self {
            options: Maintenance::new(target),
        }
    }
    common!();
    sampling!();
    /// Set an overview creation option, such as COMPRESS.
    pub fn overview_option(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.options.creation.set(key.into(), value.into());
        self
    }
    /// Maintain synchronously.
    ///
    /// # Errors
    /// See [`Self::run_with`] for validation and execution errors.
    pub fn run(self) -> Result<Report> {
        self.run_with(&mut Control::default())
    }
    /// Maintain with borrowed progress/cancellation; failure does not roll back.
    ///
    /// # Errors
    /// Returns an error for invalid levels or bands, unsupported storage or targets,
    /// cancellation, or a GDAL operation or close failure.
    pub fn run_with(self, control: &mut Control<'_>) -> Result<Report> {
        self.options.run(Action::Build, control)
    }
}
/// Remove all levels in the explicitly selected storage location.
#[derive(Debug, Clone)]
#[must_use]
pub struct ClearOverviews {
    options: Maintenance,
}
impl ClearOverviews {
    /// Describe the existing target to maintain.
    pub fn new(target: impl Into<Source>) -> Self {
        Self {
            options: Maintenance::new(target),
        }
    }
    common!();
    /// Maintain synchronously.
    ///
    /// # Errors
    /// See [`Self::run_with`] for validation and execution errors.
    pub fn run(self) -> Result<Report> {
        self.run_with(&mut Control::default())
    }
    /// Maintain with borrowed progress/cancellation; failure does not roll back.
    ///
    /// # Errors
    /// Returns an error for an unsupported target or storage location, cancellation,
    /// or failure removing or closing overviews.
    pub fn run_with(self, control: &mut Control<'_>) -> Result<Report> {
        self.options.run(Action::Clear, control)
    }
}
/// Recompute existing physical overview slots without creating levels.
/// Omitting levels selects every existing slot; explicit factors match both dimensions after rounding up.
#[derive(Debug, Clone)]
#[must_use]
pub struct RefreshOverviews {
    options: Maintenance,
    bounds: Option<[f64; 4]>,
}
impl RefreshOverviews {
    /// Describe the existing target to maintain.
    pub fn new(target: impl Into<Source>) -> Self {
        Self {
            options: Maintenance::new(target),
            bounds: None,
        }
    }
    common!();
    sampling!();
    /// Refresh only pixels intersecting this source-CRS rectangle (GDAL 3.12+).
    /// Partial windows use sparse temporary storage under CPL_TMPDIR or the system temp directory.
    pub fn region(mut self, bounds: [f64; 4]) -> Self {
        self.bounds = Some(bounds);
        self
    }
    /// Maintain synchronously.
    ///
    /// # Errors
    /// See [`Self::run_with`] for validation and execution errors.
    pub fn run(self) -> Result<Report> {
        self.run_with(&mut Control::default())
    }
    /// Maintain with borrowed progress/cancellation; failure does not roll back.
    ///
    /// # Errors
    /// Returns an error for an unsupported target, overview layout or regional grid,
    /// cancellation, or a GDAL read, write or close failure.
    pub fn run_with(self, control: &mut Control<'_>) -> Result<Report> {
        self.options.run(Action::Refresh(self.bounds), control)
    }
}
