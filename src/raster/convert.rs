//! Low-level raster operations on an existing GDAL dataset.
//!
//! All functions return [`crate::operation::Result`]. A callback returning false
//! requests cancellation. A panic is reported by [`Error::is_callback_panicked`].
//! Use [`std::error::Error::source`] to downcast a native cause to [`GdalError`].
//! Captured CPL failures retain their error numbers and omit sensitive text.
//! A failing algorithm status alone has no native error to downcast.
//!
//! Inputs and in-place targets remain with the caller. Close each returned dataset
//! before its source. On failure, owned outputs are closed and secondary failures
//! appear in [`Error::cleanup_errors`]. Partial writes are not rolled back.

pub use super::DemMode;
use crate::{
    dataset,
    gdal_ext::{
        diagnostics::Diagnostics,
        execution::close,
        ffi,
        progress::{GDAL_PROGRESS_TRAMPOLINE, ProgressCallbackState},
        query::finish_progress,
        raster::utility::{DemOptions, Options, TranslateOptions, WarpOptions},
    },
    operation::{Error, ErrorKind, OutputState, Result, Severity, Stage},
};
use gdal::{Dataset, DriverManager, errors::GdalError};
use std::{ffi::CString, path::Path};

/// Shared GDAL progress payload. Callbacks may execute on native worker threads.
/// The preferred type path is [`crate::operation::Progress`].
pub use crate::operation::Progress as GdalOperationProgress;

/// Reproject or combine raster data using native GDAL Warp arguments.
///
/// # Errors
/// Returns errors for invalid arguments or paths, callback cancellation or panic,
/// and GDAL failures. The returned dataset is owned by the caller.
pub fn warp_to_path_with_progress<F>(
    source: &Dataset,
    target: &Path,
    args: Vec<&str>,
    progress: F,
) -> Result<Dataset>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    run_utility(
        "warp",
        source,
        target,
        || WarpOptions::try_new(args).map(Options::Warp),
        None,
        progress,
    )
}

/// Convert a raster with [gdal_translate](https://gdal.org/en/stable/programs/gdal_translate.html) arguments.
///
/// # Errors
/// Returns errors for invalid arguments or paths, callback cancellation or panic,
/// and GDAL failures. Close the returned dataset before the source if it is a VRT.
pub fn translate_to_path_with_progress<F>(
    source: &Dataset,
    target: &Path,
    args: Vec<&str>,
    progress: F,
) -> Result<Dataset>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    run_utility(
        "translate",
        source,
        target,
        || TranslateOptions::try_new(args).map(Options::Translate),
        None,
        progress,
    )
}

/// Run a native DEM operation on a borrowed dataset and return the owned output.
///
/// # Errors
/// Returns errors for invalid arguments or paths, callback cancellation or panic,
/// and GDAL processing failures.
pub fn dem_to_path_with_progress<F>(
    source: &Dataset,
    target: &Path,
    mode: DemMode,
    args: &[String],
    progress: F,
) -> Result<Dataset>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    run_utility(
        "DEM",
        source,
        target,
        || DemOptions::try_new(args.iter().map(String::as_str)).map(Options::Dem),
        Some(mode),
        progress,
    )
}

fn run_utility(
    name: &'static str,
    source: &Dataset,
    target: &Path,
    options: impl FnOnce() -> gdal::errors::Result<Options>,
    mode: Option<DemMode>,
    progress: impl FnMut(GdalOperationProgress) -> bool + Send,
) -> Result<Dataset> {
    let output = run(name, progress, |callback, output| {
        let mut options = options().map_err(prepare_error)?;
        let path = ffi::path_to_c_string(target).map_err(prepare_error)?;
        let mode = mode.map(|m| CString::new(m.name()).expect("static DEM mode"));
        let outcome = options.execute(
            std::slice::from_ref(source),
            &path,
            mode.as_deref().map(|m| (m, None)),
            callback,
        );
        *output = outcome.output;
        if outcome.usage_error {
            let error = Error::new(
                ErrorKind::InvalidArgument,
                Stage::Execute,
                format!("GDAL {name} rejected the arguments"),
            );
            return Err(match outcome.error {
                Some(source) => error.with_source(redacted(source)),
                None => error,
            });
        }
        if let Some(source) = outcome.error {
            return Err(Error::new(
                ErrorKind::Processing,
                Stage::Execute,
                format!("GDAL {name} failed"),
            )
            .with_source(redacted(source)));
        }
        Ok(())
    })?;
    Ok(output.expect("successful GDAL utility returned an output"))
}

fn prepare_error(error: GdalError) -> Error {
    Error::native(Stage::Prepare, redacted(error))
}

fn inspect_error(error: GdalError) -> Error {
    crate::gdal_ext::query::inspect_error(redacted(error))
}

fn processing_error(error: GdalError) -> Error {
    super::execute::processing_error(redacted(error))
}

fn redacted(mut error: GdalError) -> GdalError {
    redact(&mut error);
    error
}

fn redact(error: &mut GdalError) {
    if let GdalError::CplError { msg, .. } | GdalError::NullPointer { msg, .. } = error {
        *msg = safe_message(msg).into();
    }
}

fn safe_message(message: &str) -> &'static str {
    // CPL messages can contain dataset names or credentials. Retain only safe suffixes.
    [
        "Write operation not permitted on dataset opened in read-only mode",
        "No such file or directory",
    ]
    .into_iter()
    .find(|text| message.ends_with(text))
    .unwrap_or("GDAL diagnostic text withheld")
}

fn run(
    name: &'static str,
    mut progress: impl FnMut(GdalOperationProgress) -> bool + Send,
    call: impl FnOnce(&mut ProgressCallbackState<'_>, &mut Option<Dataset>) -> Result<()>,
) -> Result<Option<Dataset>> {
    let diagnostics = Diagnostics::enter();
    let mut callback = ProgressCallbackState::new(&mut progress);
    // A rejected completion callback can coincide with a non-null output handle.
    // Keep it outside the result so the failure path can check GDALClose.
    let mut output = None;
    let result = call(&mut callback, &mut output);
    // GDAL 3.10 through 3.12.1 can report a failed min/max probe while
    // successfully creating empty contours. Never mask a second failure.
    let native_failed = diagnostics.failures() != 0
        && !(name == "contour"
            && result.is_ok()
            && diagnostics.only_failure_is(
                1, // CPLE_AppDefined
                "Failed to compute min/max, no valid pixels found in sampling.",
            ));
    let result = if result.is_ok() && native_failed {
        Err(Error::new(
            ErrorKind::Processing,
            Stage::Execute,
            format!("GDAL {name} reported a failure"),
        ))
    } else {
        result
    };
    let Err(error) = finish_progress(&callback, result) else {
        return Ok(output);
    };
    let mut failure = Some(error);
    close(output, Stage::CloseOutput, &mut failure);
    let mut error = failure.expect("close preserves the primary error");
    if matches!(error.stage(), Stage::Execute | Stage::OpenOutput) {
        error.output_state = OutputState::MayHaveChanged;
    }
    error.report = diagnostics.take_report();
    for diagnostic in &mut error.report.diagnostics {
        diagnostic.message = safe_message(&diagnostic.message).into();
    }
    for cleanup in &mut error.cleanup {
        redact(&mut cleanup.source);
    }
    // A diagnostic from close alone belongs to cleanup, never to the primary failure.
    if native_failed
        && let Some(failure) = error
            .diagnostics()
            .iter()
            .find(|d| d.severity != Severity::Warning)
    {
        let source = GdalError::CplError {
            class: if failure.severity == Severity::Fatal {
                gdal_sys::CPLErr::CE_Fatal
            } else {
                gdal_sys::CPLErr::CE_Failure
            },
            number: failure.number,
            msg: failure.message.clone(),
        };
        error = error.with_source(source);
    }
    Err(error)
}

fn run_algorithm(
    name: &'static str,
    progress: impl FnMut(GdalOperationProgress) -> bool + Send,
    call: impl FnOnce(
        &mut ProgressCallbackState<'_>,
        &mut Option<Dataset>,
    ) -> Result<gdal_sys::CPLErr::Type>,
) -> Result<Option<Dataset>> {
    run(name, progress, |callback, output| {
        let status = call(callback, output)?;
        if status != gdal_sys::CPLErr::CE_None {
            return Err(Error::new(
                ErrorKind::Processing,
                Stage::Execute,
                format!("GDAL {name} failed (status {status})"),
            ));
        }
        if let Some(output) = output {
            output.flush_cache().map_err(processing_error)?;
        }
        Ok(())
    })
}

fn create_geopackage(target: &Path) -> Result<Dataset> {
    let driver = DriverManager::get_driver_by_name("GPKG").map_err(|e| {
        Error::unsupported("GeoPackage driver is unavailable").with_source(redacted(e))
    })?;
    let path = dataset::local_name(target)?;
    // SAFETY: the driver and byte-preserving path outlive GDALCreate. No creation options are supplied.
    let raw = unsafe {
        gdal_sys::GDALCreate(
            driver.c_driver(),
            path.as_ptr(),
            0,
            0,
            0,
            gdal_sys::GDALDataType::GDT_Unknown,
            std::ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(Error::native(
            Stage::OpenOutput,
            redacted(ffi::last_null_pointer_err("GDALCreate")),
        ));
    }
    // SAFETY: successful creation transfers one owned dataset handle.
    Ok(unsafe { Dataset::from_c_dataset(raw) })
}

/// Polygonize classified pixels using the validity mask and a cancellable native callback.
/// Integer GDALPolygonize preserves Int64 category values without float32 rounding.
///
/// # Errors
/// Returns errors for invalid band indices or output paths, callback cancellation or
/// panic, and GDAL failures while reading, creating or populating the output.
pub fn polygonize_to_path_with_progress<F>(
    source: &Dataset,
    band_index: usize,
    target: &Path,
    eight_connected: bool,
    field: &str,
    progress: F,
) -> Result<Dataset>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    use gdal::{
        cpl::CslStringList,
        vector::{LayerAccess, LayerOptions, OGRFieldType},
    };
    dataset::validate_text(field, "polygonize field")?;
    let output = run_algorithm("polygonize", progress, |callback, output| {
        let band = source.rasterband(band_index).map_err(prepare_error)?;
        let mask = band.open_mask_band().map_err(inspect_error)?;
        let srs = source.spatial_ref().map_err(inspect_error)?;
        let mut options = CslStringList::new();
        if eight_connected {
            options
                .set_name_value("8CONNECTED", "8")
                .map_err(prepare_error)?;
        }
        let output = output.insert(create_geopackage(target)?);
        let layer = output
            .create_layer(LayerOptions {
                name: "polygons",
                srs: Some(&srs),
                ..Default::default()
            })
            .map_err(processing_error)?;
        layer
            .create_defn_fields(&[(field, OGRFieldType::OFTInteger64)])
            .map_err(processing_error)?;
        // SAFETY: all GDAL handles and the callback remain alive for this synchronous
        // operation; options are null terminated and callback trampoline catches panics.
        Ok(unsafe {
            gdal_sys::GDALPolygonize(
                band.c_rasterband(),
                mask.c_rasterband(),
                layer.c_layer(),
                0,
                options.as_ptr(),
                GDAL_PROGRESS_TRAMPOLINE,
                callback.user_data(),
            )
        })
    })?;
    Ok(output.expect("polygonize created an output"))
}

/// Burn one geometry with cancellation during GDAL's raster chunks.
///
/// # Errors
/// Requires a single-band target. Invalid arguments, callback cancellation or
/// panic, and GDAL failures return errors. The target may already have changed.
pub fn rasterize_geometry_with_progress<F>(
    target: &mut Dataset,
    geometry: &gdal::vector::Geometry,
    value: f64,
    all_touched: bool,
    progress: F,
) -> Result<()>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    use gdal::cpl::CslStringList;
    if target.raster_count() != 1 || !value.is_finite() {
        return Err(Error::invalid(
            "rasterize requires one target band and a finite value",
        ));
    }
    run_algorithm("rasterize", progress, |callback, _| {
        let mut options = CslStringList::new();
        options
            .set_name_value("ALL_TOUCHED", if all_touched { "TRUE" } else { "FALSE" })
            .map_err(prepare_error)?;
        options
            .set_name_value("CHUNKYSIZE", "256")
            .map_err(prepare_error)?;
        let band = 1;
        // SAFETY: the geometry, dataset, options, callback and scalar arrays outlive
        // the synchronous call. GDAL borrows geometry handles and does not own them.
        Ok(unsafe {
            let geometry = geometry.c_geometry();
            gdal_sys::GDALRasterizeGeometries(
                target.c_dataset(),
                1,
                &band,
                1,
                &geometry,
                None,
                std::ptr::null_mut(),
                &value,
                options.as_ptr(),
                GDAL_PROGRESS_TRAMPOLINE,
                callback.user_data(),
            )
        })
    })
    .map(|_| ())
}

/// Fill masked pixels of a single-band dataset in place, with native cancellation.
/// The caller controls validity through the band's mask and preserves original values.
///
/// # Errors
/// Returns errors for invalid interpolation parameters, callback cancellation or
/// panic, and GDAL failures. The target band may already have changed.
pub fn fill_nodata_with_progress<F>(
    target: &mut Dataset,
    max_distance: f64,
    smoothing_iterations: u32,
    progress: F,
) -> Result<()>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    if target.raster_count() != 1
        || !max_distance.is_finite()
        || max_distance <= 0.
        || smoothing_iterations > 100
    {
        return Err(Error::invalid(
            "fill nodata requires one band, a positive finite distance and 0..100 smoothing iterations",
        ));
    }
    run_algorithm("fill nodata", progress, |callback, _| {
        let band = target.rasterband(1).map_err(inspect_error)?;
        let mask = band.open_mask_band().map_err(inspect_error)?;
        // SAFETY: borrowed band/mask handles and callback remain alive throughout
        // this synchronous GDAL operation; the callback trampoline catches panics.
        Ok(unsafe {
            gdal_sys::GDALFillNodata(
                band.c_rasterband(),
                mask.c_rasterband(),
                max_distance,
                0,
                smoothing_iterations as i32,
                std::ptr::null_mut(),
                GDAL_PROGRESS_TRAMPOLINE,
                callback.user_data(),
            )
        })
    })
    .map(|_| ())
}

/// Sieve integer class codes of a single-band dataset in place with its validity mask.
/// Callers should encode categories into small integer codes before calling GDAL.
///
/// # Errors
/// Returns errors for an invalid threshold, callback cancellation or panic, and
/// GDAL failures. The target band may already have changed.
pub fn sieve_with_progress<F>(
    target: &mut Dataset,
    threshold: i32,
    eight_connected: bool,
    mut progress: F,
) -> Result<()>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    use std::sync::atomic::{AtomicUsize, Ordering};

    if target.raster_count() != 1 || threshold < 1 {
        return Err(Error::invalid(
            "sieve requires one band and a positive threshold",
        ));
    }
    let rows = AtomicUsize::new(0);
    let track = |event: GdalOperationProgress| {
        if event.fraction < 1.0 {
            rows.fetch_add(1, Ordering::Relaxed);
        }
        progress(event)
    };
    run_algorithm("sieve", track, |callback, _| {
        let band = target.rasterband(1).map_err(inspect_error)?;
        let mask = band.open_mask_band().map_err(inspect_error)?;
        // SAFETY: GDAL explicitly supports an in-place destination. All handles and
        // the callback outlive the synchronous call; no pointer is retained by GDAL.
        let status = unsafe {
            gdal_sys::GDALSieveFilter(
                band.c_rasterband(),
                mask.c_rasterband(),
                band.c_rasterband(),
                threshold,
                if eight_connected { 8 } else { 4 },
                std::ptr::null_mut(),
                GDAL_PROGRESS_TRAMPOLINE,
                callback.user_data(),
            )
        };
        // GDAL's empty-polygon fast path can report success after a failed first
        // pass, even without a new CPL diagnostic for a cached VRT open failure.
        // That pass reports each completed row. Only a real read can confirm failure.
        let row = rows.load(Ordering::Relaxed);
        if status == gdal_sys::CPLErr::CE_None
            && row < band.y_size()
            && callback.interruption().is_none()
        {
            return verify_sieve_row(&band, &mask, row);
        }
        Ok(status)
    })
    .map(|_| ())
}

fn verify_sieve_row(
    band: &gdal::raster::RasterBand<'_>,
    mask: &gdal::raster::RasterBand<'_>,
    row: usize,
) -> Result<gdal_sys::CPLErr::Type> {
    let mut buffer = [0u8; 4096];
    let width = band.x_size();
    for x in (0..width).step_by(buffer.len()) {
        let len = (width - x).min(buffer.len());
        for source in [band, mask] {
            match source.read_into_slice(
                (x as isize, row as isize),
                (len, 1),
                (len, 1),
                &mut buffer[..len],
                None,
            ) {
                Ok(()) => {}
                Err(GdalError::CplError { class, .. }) => return Ok(class),
                Err(error) => return Err(processing_error(error)),
            }
        }
    }
    Ok(gdal_sys::CPLErr::CE_None)
}

/// Generate line contours in a CRS-preserving GeoPackage with a real elevation field.
/// Input invalid pixels must already be normalized to the band's explicit NoData.
///
/// # Errors
/// Requires a single-band source. Invalid arguments, callback cancellation or
/// panic, and GDAL failures while creating or populating the output return errors.
pub fn contour_to_path_with_progress<F>(
    source: &Dataset,
    target: &Path,
    interval: f64,
    base: f64,
    field: &str,
    progress: F,
) -> Result<Dataset>
where
    F: FnMut(GdalOperationProgress) -> bool + Send,
{
    use gdal::{
        cpl::CslStringList,
        vector::{LayerAccess, LayerOptions, OGRFieldType, OGRwkbGeometryType},
    };
    if source.raster_count() != 1 || !interval.is_finite() || interval <= 0. || !base.is_finite() {
        return Err(Error::invalid(
            "contour requires one band, a positive finite interval and a finite base",
        ));
    }
    dataset::validate_text(field, "contour field")?;
    let output = run_algorithm("contour", progress, |callback, output| {
        let band = source.rasterband(1).map_err(inspect_error)?;
        let srs = source.spatial_ref().map_err(inspect_error)?;
        let mut options = CslStringList::new();
        options
            .set_name_value("LEVEL_INTERVAL", &interval.to_string())
            .map_err(prepare_error)?;
        options
            .set_name_value("LEVEL_BASE", &base.to_string())
            .map_err(prepare_error)?;
        options
            .set_name_value("ELEV_FIELD", "0")
            .map_err(prepare_error)?;
        if let Some(nodata) = band.no_data_value() {
            options
                .set_name_value("NODATA", &nodata.to_string())
                .map_err(prepare_error)?;
        }
        let output = output.insert(create_geopackage(target)?);
        let layer = output
            .create_layer(LayerOptions {
                name: "contours",
                srs: Some(&srs),
                ty: OGRwkbGeometryType::wkbLineString,
                ..Default::default()
            })
            .map_err(processing_error)?;
        layer
            .create_defn_fields(&[(field, OGRFieldType::OFTReal)])
            .map_err(processing_error)?;
        // SAFETY: dataset/layer handles, C string options and progress state remain
        // alive for the synchronous call. The callback trampoline catches panics.
        Ok(unsafe {
            gdal_sys::GDALContourGenerateEx(
                band.c_rasterband(),
                layer.c_layer(),
                options.as_ptr(),
                GDAL_PROGRESS_TRAMPOLINE,
                callback.user_data(),
            )
        })
    })?;
    Ok(output.expect("contour created an output"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::SpatialError;
    use anyhow::Result;
    use gdal::{raster::Buffer, spatial_ref::SpatialRef, vector::LayerAccess};
    use std::error::Error as _;
    use tempfile::TempDir;

    fn assert_native_failure(error: Error, operation: &str) {
        let Some(GdalError::CplError { class, number, msg }) =
            error.source().and_then(|source| source.downcast_ref())
        else {
            panic!("{operation} lost the GDAL error: {error:#}");
        };
        assert!(error.is_processing());
        assert_eq!(error.stage(), Stage::Execute);
        assert_eq!(error.output_state(), OutputState::MayHaveChanged);
        assert_eq!(*class, gdal_sys::CPLErr::CE_Failure);
        assert_ne!(*number, 0);
        assert!(error.to_string().contains(operation));
        assert!(!format!("{error:?}").contains("private-source"));
        assert!(!msg.contains("private-source"));
        assert!(
            error
                .diagnostics()
                .iter()
                .all(|d| !d.message.contains("private-source"))
        );
        assert!(!msg.is_empty());
    }

    fn assert_interrupted(error: Error, panics: bool) {
        assert_eq!(error.is_cancelled(), !panics);
        assert_eq!(error.is_callback_panicked(), panics);
        assert_eq!(error.stage(), Stage::Execute);
        assert_eq!(error.output_state(), OutputState::MayHaveChanged);
    }

    #[test]
    fn rasterize_preserves_the_native_write_failure() -> Result<()> {
        use crate::raster::test_support::{fixture, pixels};

        let dir = TempDir::new()?;
        let path = dir.path().join("private-source.tif");
        fixture(&path, 2, 2, &[0u8; 4])?;
        let mut target = Dataset::open(&path)?;
        let geometry = gdal::vector::Geometry::from_wkt("POINT (0.5 1.5)")?;
        let error = rasterize_geometry_with_progress(&mut target, &geometry, 9., false, |_| true)
            .unwrap_err();
        assert!(
            error
                .source()
                .unwrap()
                .to_string()
                .contains("Write operation not permitted"),
            "{error:#}"
        );
        assert_native_failure(error, "rasterize");
        target.close()?;
        assert_eq!(pixels(&path)?, [0.; 4]);

        let mut writable = DriverManager::get_driver_by_name("MEM")?
            .create_with_band_type::<u8, _>("", 2, 2, 1)?;
        writable.set_geo_transform(&[0., 1., 0., 2., 0., -1.])?;
        // SAFETY: CPL copies this static C string into the calling thread's error state.
        unsafe {
            gdal_sys::CPLErrorSetState(gdal_sys::CPLErr::CE_Failure, 42, c"stale error".as_ptr())
        };
        rasterize_geometry_with_progress(&mut writable, &geometry, 9., false, |_| true)?;
        // SAFETY: reset only this test thread's synthetic CPL state.
        unsafe { gdal_sys::CPLErrorReset() };
        assert_eq!(
            writable.rasterband(1)?.read_band_as::<u8>()?.data(),
            &[9, 0, 0, 0]
        );
        Ok(())
    }

    #[test]
    fn only_successful_contours_tolerate_the_empty_band_min_max_diagnostic() {
        use gdal_sys::CPLErr::{CE_Failure, CE_None};
        let probe = |name, status, number, extra| {
            run_algorithm(
                name,
                |_| true,
                |_, _| {
                    // SAFETY: static messages have no format arguments.
                    unsafe {
                        gdal_sys::CPLError(
                            CE_Failure,
                            number,
                            c"Failed to compute min/max, no valid pixels found in sampling."
                                .as_ptr(),
                        );
                        if extra {
                            gdal_sys::CPLError(
                                CE_Failure,
                                3,
                                c"private-source: read error".as_ptr(),
                            );
                        }
                    }
                    Ok(status)
                },
            )
        };
        assert!(probe("contour", CE_None, 1, false).is_ok());
        for error in [
            probe("sieve", CE_None, 1, false).unwrap_err(),
            probe("contour", CE_Failure, 1, false).unwrap_err(),
            probe("contour", CE_None, 3, false).unwrap_err(),
            probe("contour", CE_None, 1, true).unwrap_err(),
        ] {
            assert!(error.is_processing());
            assert_eq!(error.output_state(), OutputState::MayHaveChanged);
        }
    }

    #[test]
    fn native_status_without_a_diagnostic_is_not_cancellation() {
        let error =
            run_algorithm("sieve", |_| true, |_, _| Ok(gdal_sys::CPLErr::CE_Failure)).unwrap_err();
        assert!(error.to_string().contains(&format!(
            "GDAL sieve failed (status {})",
            gdal_sys::CPLErr::CE_Failure
        )));
        assert!(error.is_processing());
        assert!(!error.is_cancelled());
        assert_eq!(error.stage(), Stage::Execute);
        assert_eq!(error.output_state(), OutputState::MayHaveChanged);
        assert!(error.source().is_none());
    }

    #[test]
    fn native_interrupt_number_without_a_callback_decision_is_processing_failure() {
        let error = run_algorithm(
            "sieve",
            |_| true,
            |_, _| {
                // SAFETY: the static format contains no arguments.
                unsafe {
                    gdal_sys::CPLError(
                        gdal_sys::CPLErr::CE_Failure,
                        9,
                        c"private-source: callback panicked or cancelled".as_ptr(),
                    );
                }
                Ok(gdal_sys::CPLErr::CE_None)
            },
        )
        .unwrap_err();
        assert!(!error.is_cancelled());
        assert!(!error.is_callback_panicked());
        assert_eq!(error.diagnostics()[0].number, 9);
        assert_native_failure(error, "sieve");
    }

    #[test]
    fn rejected_completion_retains_a_deferred_output_close_failure() -> Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("private-source.vrt");
        std::fs::create_dir(&path)?;
        // VRT writes its XML on close. A directory at that path makes the write fail.
        let dataset = DriverManager::get_driver_by_name("VRT")?
            .create_with_band_type::<u8, _>(&path, 2, 2, 1)?;
        let error = run(
            "translate",
            |_| false,
            |callback, output| {
                *output = Some(dataset);
                crate::gdal_ext::query::pulse(callback, 1., c"finished")
            },
        )
        .unwrap_err();
        assert!(error.has_cleanup_failure());
        assert_eq!(error.cleanup_errors().len(), 1);
        let cleanup = &error.cleanup_errors()[0];
        assert_eq!(cleanup.stage, Stage::CloseOutput);
        assert!(
            !cleanup
                .source()
                .unwrap()
                .to_string()
                .contains("private-source")
        );
        assert!(error.source().is_none());
        assert_interrupted(error, false);
        Ok(())
    }

    #[test]
    fn invalid_inputs_do_not_enter_the_write_or_close_borrowed_handles() -> Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("absent.tif");
        let mut dataset = source(2, 2, vec![1., 2., 3., 4.])?;
        let geometry = gdal::vector::Geometry::from_wkt("POINT (1 1)")?;
        for error in [
            warp_to_path_with_progress(&dataset, &path, vec!["bad\0arg"], |_| true).unwrap_err(),
            translate_to_path_with_progress(&dataset, &path, vec!["bad\0arg"], |_| true)
                .unwrap_err(),
            dem_to_path_with_progress(
                &dataset,
                &path,
                DemMode::Hillshade,
                &["bad\0arg".to_owned()],
                |_| true,
            )
            .unwrap_err(),
            polygonize_to_path_with_progress(&dataset, 0, &path, false, "value", |_| true)
                .unwrap_err(),
            contour_to_path_with_progress(&dataset, &path, 0., 0., "height", |_| true).unwrap_err(),
            rasterize_geometry_with_progress(&mut dataset, &geometry, f64::NAN, false, |_| true)
                .unwrap_err(),
            fill_nodata_with_progress(&mut dataset, 0., 0, |_| true).unwrap_err(),
            sieve_with_progress(&mut dataset, 0, false, |_| true).unwrap_err(),
        ] {
            assert!(error.is_invalid_argument());
            assert_eq!(error.stage(), Stage::Prepare);
            assert_eq!(error.output_state(), OutputState::NotModified);
            assert!(!error.has_cleanup_failure());
        }
        assert!(!path.exists());
        assert_eq!(
            dataset.rasterband(1)?.read_band_as::<f64>()?.data(),
            &[1., 2., 3., 4.]
        );
        dataset.close()?;
        Ok(())
    }

    #[test]
    fn a_failed_output_open_retains_the_stage_and_native_cause() -> Result<()> {
        let dir = TempDir::new()?;
        let target = dir.path().join("private-source").join("missing.gpkg");
        let dataset = source(2, 2, vec![1., 2., 3., 4.])?;
        let error =
            polygonize_to_path_with_progress(&dataset, 1, &target, false, "value", |_| true)
                .unwrap_err();
        assert!(error.is_open_failure());
        assert_eq!(error.stage(), Stage::OpenOutput);
        assert_eq!(error.output_state(), OutputState::MayHaveChanged);
        let cause = error.source().unwrap().downcast_ref::<GdalError>().unwrap();
        assert!(!cause.to_string().contains("private-source"));
        dataset.close()?;
        Ok(())
    }

    #[test]
    fn native_read_failures_keep_their_gdal_source() -> Result<()> {
        let dir = TempDir::new()?;
        // A pooled VRT can remember a failed open without reporting its CPL error again.
        let missing = |name: &str| -> Result<Dataset> {
            let path = dir.path().join(format!("{name}.vrt"));
            std::fs::write(
                &path,
                format!(
                    r#"<VRTDataset rasterXSize="3" rasterYSize="3">
                <SRS>EPSG:4326</SRS>
                <VRTRasterBand dataType="Byte" band="1">
                    <SimpleSource>
                        <SourceFilename relativeToVRT="1">private-source-{name}.tif</SourceFilename>
                        <SourceBand>1</SourceBand>
                    </SimpleSource>
                </VRTRasterBand>
            </VRTDataset>"#
                ),
            )?;
            Ok(Dataset::open(path)?)
        };
        let polygonize = polygonize_to_path_with_progress(
            &missing("polygonize")?,
            1,
            &dir.path().join("polygon.gpkg"),
            false,
            "value",
            |_| true,
        );
        let contour = contour_to_path_with_progress(
            &missing("contour")?,
            &dir.path().join("contour.gpkg"),
            1.,
            0.,
            "height",
            |_| true,
        );
        let fill = fill_nodata_with_progress(&mut missing("fill")?, 5., 0, |_| true);
        let sieve = sieve_with_progress(&mut missing("sieve")?, 2, false, |_| true);
        assert_native_failure(polygonize.unwrap_err(), "polygonize");
        assert_native_failure(contour.unwrap_err(), "contour");
        assert_native_failure(fill.unwrap_err(), "fill nodata");
        assert_native_failure(sieve.unwrap_err(), "sieve");
        Ok(())
    }

    #[test]
    fn sieve_accepts_a_valid_empty_mask_and_updates_unmasked_pixels() -> Result<()> {
        let mut dataset = DriverManager::get_driver_by_name("MEM")?
            .create_with_band_type::<u8, _>("", 3, 3, 1)?;
        dataset.rasterband(1)?.set_no_data_value(Some(0.))?;
        dataset.rasterband(1)?.fill(0., None)?;
        sieve_with_progress(&mut dataset, 2, false, |_| true)?;
        assert_eq!(dataset.rasterband(1)?.read_band_as::<u8>()?.data(), &[0; 9]);
        dataset.rasterband(1)?.fill(1., None)?;
        dataset
            .rasterband(1)?
            .write((1, 1), (1, 1), &mut Buffer::new((1, 1), vec![9u8]))?;
        sieve_with_progress(&mut dataset, 2, false, |_| true)?;
        assert_eq!(dataset.rasterband(1)?.read_band_as::<u8>()?.data(), &[1; 9]);
        dataset.close()?;
        Ok(())
    }

    #[test]
    fn sieve_rejects_cached_read_failures_after_fully_masked_rows() -> Result<()> {
        let dir = TempDir::new()?;
        super::super::test_support::fixture(&dir.path().join("valid.tif"), 3, 1, &[0u8; 3])?;
        let open = |name: &str, row: usize| -> Result<Dataset> {
            let path = dir.path().join(format!("{name}.vrt"));
            std::fs::write(
                &path,
                format!(
                    r#"<VRTDataset rasterXSize="3" rasterYSize="3">
                <VRTRasterBand dataType="Byte" band="1">
                    <NoDataValue>0</NoDataValue>
                    <SimpleSource>
                        <SourceFilename relativeToVRT="1">{name}.tif</SourceFilename>
                        <SourceBand>1</SourceBand>
                        <SrcRect xOff="0" yOff="0" xSize="3" ySize="1"/>
                        <DstRect xOff="0" yOff="{row}" xSize="3" ySize="1"/>
                    </SimpleSource>
                </VRTRasterBand>
            </VRTDataset>"#
                ),
            )?;
            Ok(Dataset::open(path)?)
        };
        // Keep the shared proxy pool alive across the failed opens.
        let valid = open("valid", 0)?;
        let _ = valid.rasterband(1)?.read_band_as::<u8>()?;
        for row in [0, 2] {
            let mut missing = open(&format!("missing-{row}"), row)?;
            for _ in 0..2 {
                let error = sieve_with_progress(&mut missing, 2, false, |_| true)
                    .expect_err("an unreadable row cannot be a successful empty sieve");
                assert!(error.is_processing());
                assert_eq!(error.stage(), Stage::Execute);
                assert_eq!(error.output_state(), OutputState::MayHaveChanged);
            }
        }
        valid.close()?;
        Ok(())
    }

    #[test]
    fn path_destinations_close_independently_of_the_borrowed_source() -> Result<()> {
        use crate::raster::test_support::{fixture, pixels};
        let dir = TempDir::new()?;
        let src = dir.path().join("source.tif");
        fixture(&src, 2, 2, &[1u8, 2, 3, 4])?;
        let source = Dataset::open(&src)?;
        for warp in [false, true] {
            let path = dir.path().join(format!("converted-{warp}.tif"));
            let output = if warp {
                warp_to_path_with_progress(&source, &path, vec!["-of", "GTiff"], |_| true)?
            } else {
                translate_to_path_with_progress(&source, &path, vec!["-of", "GTiff"], |_| true)?
            };
            output.close()?;
            assert_eq!(pixels(&path)?, [1., 2., 3., 4.]);
            assert_eq!(
                source.rasterband(1)?.read_band_as::<u8>()?.data(),
                &[1, 2, 3, 4]
            );
        }
        source.close()?;
        assert_eq!(pixels(&src)?, [1., 2., 3., 4.]);
        Ok(())
    }

    fn create_epsg4326_source(path: &Path) {
        const SIZE: usize = 256;

        let driver = DriverManager::get_driver_by_name("GTiff").expect("GTiff driver");
        let mut ds = driver
            .create_with_band_type::<u8, _>(path, SIZE, SIZE, 1)
            .expect("create source");
        ds.set_geo_transform(&[-10.0, 0.01, 0.0, 10.0, 0.0, -0.01])
            .expect("geo transform");
        ds.set_spatial_ref(&SpatialRef::from_epsg(4326).expect("EPSG:4326"))
            .expect("spatial ref");

        let data: Vec<u8> = (0..(SIZE * SIZE)).map(|i| (i % 251) as u8).collect();
        let mut buffer = Buffer::new((SIZE, SIZE), data);
        ds.rasterband(1)
            .expect("band 1")
            .write((0, 0), (SIZE, SIZE), &mut buffer)
            .expect("write source data");
        ds.flush_cache().expect("flush");
    }

    #[test]
    fn warp_to_path_reports_progress() {
        let dir = TempDir::new().expect("temp dir");
        let src = dir.path().join("source.tif");
        let dst = dir.path().join("warped.tif");
        create_epsg4326_source(&src);
        let src_ds = Dataset::open(&src).expect("open source");

        let mut calls = Vec::new();
        let _warped = warp_to_path_with_progress(
            &src_ds,
            &dst,
            vec![
                "-t_srs",
                "EPSG:3857",
                "-r",
                "bilinear",
                "-of",
                "GTiff",
                "-co",
                "TILED=YES",
                "-overwrite",
            ],
            |progress| {
                calls.push(progress.fraction);
                true
            },
        )
        .expect("warp");

        assert!(!calls.is_empty(), "warp progress should be invoked");
        assert!(calls.iter().any(|fraction| *fraction >= 0.99));
    }

    #[test]
    fn translate_to_path_reports_progress() {
        let dir = TempDir::new().expect("temp dir");
        let src = dir.path().join("source.tif");
        let dst = dir.path().join("output.tif");
        create_epsg4326_source(&src);
        let src_ds = Dataset::open(&src).expect("open source");

        let mut calls = Vec::new();
        let _translated =
            translate_to_path_with_progress(&src_ds, &dst, vec!["-of", "GTiff"], |progress| {
                calls.push(progress.fraction);
                true
            })
            .expect("translate");

        assert!(!calls.is_empty(), "translate progress should be invoked");
        assert!(calls.iter().any(|fraction| *fraction >= 0.99));
    }

    #[test]
    fn multi_threaded_warp_serializes_callbacks_and_isolates_handled_errors() -> Result<()> {
        let directory = TempDir::new()?;
        let path = directory.path().join("source.tif");
        create_epsg4326_source(&path);
        let source = Dataset::open(&path)?;
        let diagnostics = Diagnostics::enter();
        let mut threads = std::collections::HashSet::new();
        let output = warp_to_path_with_progress(
            &source,
            &directory.path().join("multi.tif"),
            vec![
                "-of",
                "GTiff",
                "-t_srs",
                "EPSG:3857",
                "-ts",
                "1024",
                "1024",
                "-multi",
                "-wm",
                "0.1",
            ],
            |_| {
                threads.insert(std::thread::current().id());
                assert!(Dataset::open("/definitely/absent/spatial-core-warp-callback").is_err());
                true
            },
        )?;
        output.close()?;
        assert!(
            threads.len() > 1,
            "this regression must exercise native worker callbacks"
        );
        assert_eq!(
            diagnostics.failures(),
            0,
            "handled callback errors must not be replayed as warp failures"
        );
        Ok(())
    }

    #[test]
    fn native_progress_rejection_and_panic_return_errors() -> Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("source.tif");
        create_epsg4326_source(&path);
        let source = Dataset::open(&path)?;
        for (format, warp) in [
            ("VRT", false),
            ("VRT", true),
            ("GTiff", false),
            ("GTiff", true),
        ] {
            for panics in [false, true] {
                for threshold in [0.0, 1.0] {
                    let target = dir
                        .path()
                        .join(format!("{format}-{warp}-{panics}-{threshold}"));
                    let mut rejected = false;
                    let callback = |progress: GdalOperationProgress| {
                        if progress.fraction < threshold {
                            return true;
                        }
                        rejected = true;
                        assert!(!panics, "callback failed");
                        false
                    };
                    let result = if warp {
                        warp_to_path_with_progress(
                            &source,
                            &target,
                            vec!["-of", format, "-t_srs", "EPSG:3857"],
                            callback,
                        )
                    } else {
                        translate_to_path_with_progress(
                            &source,
                            &target,
                            vec!["-of", format],
                            callback,
                        )
                    };
                    // GDAL 3.8 can create VRTs without progress; GTiff must exercise cancellation.
                    if format == "GTiff" {
                        assert!(rejected, "the native operation must invoke the callback");
                    }
                    assert_eq!(
                        result.is_err(),
                        rejected,
                        "format={format}, warp={warp}, panics={panics}, at={threshold}"
                    );
                    match result {
                        Ok(output) => output.close()?,
                        Err(error) => assert_interrupted(error, panics),
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unix_output_paths_preserve_bytes_without_overwriting_lossy_aliases() -> Result<()> {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let dir = TempDir::new()?;
        let source_path = dir.path().join("source.tif");
        create_epsg4326_source(&source_path);
        let source = Dataset::open(&source_path)?;
        for operation in ["translate", "warp", "dem"] {
            let mut name = operation.as_bytes().to_vec();
            name.extend_from_slice(b"_\xff.tif");
            let target = dir.path().join(OsString::from_vec(name));
            let lossy = std::path::PathBuf::from(target.to_string_lossy().as_ref());
            std::fs::write(&lossy, b"existing file")?;
            // Some Unix filesystems reject invalid UTF-8 instead of preserving raw bytes.
            let supported = match std::fs::File::create(&target) {
                Ok(file) => {
                    drop(file);
                    std::fs::remove_file(&target)?;
                    true
                }
                Err(error) if matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => {
                    false
                }
                Err(error) => return Err(error.into()),
            };
            let result = match operation {
                "translate" => {
                    translate_to_path_with_progress(&source, &target, vec!["-of", "GTiff"], |_| {
                        true
                    })
                }
                "warp" => {
                    warp_to_path_with_progress(&source, &target, vec!["-of", "GTiff"], |_| true)
                }
                _ => dem_to_path_with_progress(&source, &target, DemMode::Hillshade, &[], |_| true),
            };
            if supported {
                let output = result?;
                assert_eq!(output.raster_size(), source.raster_size());
                drop(output);
                assert!(target.is_file(), "{operation} changed the output path");
            } else {
                assert!(result.is_err(), "{operation} accepted an unsupported path");
            }
            assert_eq!(std::fs::read(&lossy)?, b"existing file");
        }
        Ok(())
    }

    #[test]
    fn polygonize_masks_nodata_and_respects_connectivity() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut source = DriverManager::get_driver_by_name("MEM")?
            .create_with_band_type::<f64, _>("", 2, 2, 1)?;
        source.set_spatial_ref(&SpatialRef::from_epsg(3857)?)?;
        source.set_geo_transform(&[0., 1., 0., 2., 0., -1.])?;
        source.rasterband(1)?.set_no_data_value(Some(-9999.))?;
        source.rasterband(1)?.write(
            (0, 0),
            (2, 2),
            &mut Buffer::new((2, 2), vec![7., -9999., -9999., 7.]),
        )?;
        let four = polygonize_to_path_with_progress(
            &source,
            1,
            &dir.path().join("four.gpkg"),
            false,
            "value",
            |_| true,
        )?;
        assert_eq!(four.layer(0)?.feature_count(), 2);
        let eight = polygonize_to_path_with_progress(
            &source,
            1,
            &dir.path().join("eight.gpkg"),
            true,
            "value",
            |_| true,
        )?;
        assert_eq!(eight.layer(0)?.feature_count(), 1);
        let error = polygonize_to_path_with_progress(
            &source,
            1,
            &dir.path().join("cancelled.gpkg"),
            false,
            "value",
            |_| false,
        )
        .unwrap_err();
        assert_interrupted(error, false);
        Ok(())
    }

    #[test]
    fn rasterize_burns_values_and_checks_cancellation() -> Result<()> {
        let mut target = DriverManager::get_driver_by_name("MEM")?
            .create_with_band_type::<f64, _>("", 2, 2, 1)?;
        target.set_geo_transform(&[0., 1., 0., 2., 0., -1.])?;
        let geometry = gdal::vector::Geometry::from_wkt("POLYGON((0 0,2 0,2 2,0 2,0 0))")?;
        rasterize_geometry_with_progress(&mut target, &geometry, 9., false, |_| true)?;
        assert_eq!(
            target
                .rasterband(1)?
                .read_as::<f64>((0, 0), (2, 2), (2, 2), None)?
                .data(),
            &[9., 9., 9., 9.]
        );
        let error = rasterize_geometry_with_progress(&mut target, &geometry, 9., false, |_| false)
            .unwrap_err();
        assert_interrupted(error, false);
        target.close()?;
        Ok(())
    }

    fn source(w: usize, h: usize, pixels: Vec<f64>) -> Result<Dataset> {
        let mut ds = DriverManager::get_driver_by_name("MEM")?
            .create_with_band_type::<f64, _>("", w, h, 1)?;
        ds.set_spatial_ref(&SpatialRef::from_epsg(3857)?)?;
        ds.set_geo_transform(&[100., 2., 0., 200., 0., -2.])?;
        ds.rasterband(1)?.set_no_data_value(Some(f64::NAN))?;
        ds.rasterband(1)?
            .write((0, 0), (w, h), &mut Buffer::new((w, h), pixels))?;
        Ok(ds)
    }

    #[test]
    fn cleanup_native_callbacks_can_cancel() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut ds = source(3, 3, vec![1., 2., 3., 1., f64::NAN, 3., 1., 2., 3.])?;
        assert_interrupted(
            fill_nodata_with_progress(&mut ds, 100., 0, |_| false).unwrap_err(),
            false,
        );
        assert_interrupted(
            sieve_with_progress(&mut ds, 2, false, |_| false).unwrap_err(),
            false,
        );
        let error = contour_to_path_with_progress(
            &ds,
            &dir.path().join("cancelled.gpkg"),
            1.,
            0.,
            "height",
            |_| false,
        )
        .unwrap_err();
        assert_interrupted(error, false);
        ds.close()?;
        Ok(())
    }

    #[test]
    fn contour_rejects_cancellation_and_panic_at_completion() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let ds = source(2, 2, vec![0., 20., 0., 20.])?;
        for panics in [false, true] {
            let mut rejected = false;
            let result = contour_to_path_with_progress(
                &ds,
                &dir.path().join(format!("cancelled-{panics}.gpkg")),
                10.,
                5.,
                "height",
                |progress| {
                    if progress.fraction < 1.0 {
                        return true;
                    }
                    rejected = true;
                    assert!(!panics, "callback failed");
                    false
                },
            );
            assert!(rejected);
            assert_interrupted(result.unwrap_err(), panics);
        }
        Ok(())
    }

    #[test]
    fn dem_rejects_progress_cancellation_and_panic() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let ds = source(3, 3, vec![1., 2., 3., 1., 2., 3., 1., 2., 3.])?;
        for panics in [false, true] {
            let mut called = false;
            let result = dem_to_path_with_progress(
                &ds,
                &dir.path().join(format!("dem-{panics}.tif")),
                DemMode::Hillshade,
                &[],
                |_| {
                    called = true;
                    assert!(!panics, "callback failed");
                    false
                },
            );
            assert!(called);
            assert_interrupted(result.unwrap_err(), panics);
        }
        Ok(())
    }

    #[test]
    fn contour_native_preserves_crs_locations_elevations_and_nan_holes() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let ds = source(2, 2, vec![0., 20., 0., 20.])?;
        let mut progress = Vec::new();
        let out = contour_to_path_with_progress(
            &ds,
            &dir.path().join("contour.gpkg"),
            10.,
            5.,
            "height",
            |p| {
                progress.push(p.fraction);
                true
            },
        )?;
        assert!(!progress.is_empty());
        let mut layer = out.layer(0)?;
        assert_eq!(layer.spatial_ref().unwrap().auth_code()?, 3857);
        let mut elevations = Vec::new();
        for feature in layer.features() {
            let elevation = feature.field_as_double(0)?.unwrap();
            elevations.push(elevation);
            let geometry = feature.geometry().unwrap();
            assert_eq!(geometry.geometry_name(), "LINESTRING");
            let bounds = geometry.envelope();
            let expected = 101. + elevation / 10.;
            assert!((bounds.MinX - expected).abs() < 1e-5);
            assert!((bounds.MaxX - expected).abs() < 1e-5);
        }
        elevations.sort_by(f64::total_cmp);
        assert_eq!(elevations, vec![5., 15.]);
        let ds = source(
            3,
            3,
            vec![0., 20., f64::NAN, 0., 20., f64::NAN, 0., 20., f64::NAN],
        )?;
        let out = contour_to_path_with_progress(
            &ds,
            &dir.path().join("masked.gpkg"),
            10.,
            5.,
            "height",
            |_| true,
        )?;
        let mut layer = out.layer(0)?;
        assert_eq!(layer.feature_count(), 2);
        for feature in layer.features() {
            let geometry = feature.geometry().unwrap();
            assert!(geometry.envelope().MaxX < 104.);
        }
        let ds = source(2, 2, vec![f64::NAN; 4])?;
        let out = contour_to_path_with_progress(
            &ds,
            &dir.path().join("empty.gpkg"),
            10.,
            0.,
            "height",
            |_| true,
        )?;
        assert_eq!(out.layer(0)?.feature_count(), 0);
        let mut empty = DriverManager::get_driver_by_name("MEM")?
            .create_with_band_type::<u8, _>("", 2, 2, 1)?;
        empty.set_spatial_ref(&SpatialRef::from_epsg(3857)?)?;
        empty.rasterband(1)?.set_no_data_value(Some(0.))?;
        let out = contour_to_path_with_progress(
            &empty,
            &dir.path().join("empty_byte.gpkg"),
            10.,
            0.,
            "height",
            |_| true,
        )?;
        assert_eq!(out.layer(0)?.feature_count(), 0);
        Ok(())
    }
}
