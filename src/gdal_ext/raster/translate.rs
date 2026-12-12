use super::super::ffi::last_null_pointer_err;
use gdal::{Dataset, errors::Result};
use gdal_sys::GDALTranslate;
use std::{ffi::CStr, ptr::null_mut};

pub(crate) use super::utility::TranslateOptions;

/// Convert a raster using [GDALTranslate] and the [gdal_translate options].
///
/// [GDALTranslate]: https://gdal.org/en/stable/api/gdal_utils.html#_CPPv413GDALTranslatePKc12GDALDatasetHPK20GDALTranslateOptionsPi
/// [gdal_translate options]: https://gdal.org/en/stable/programs/gdal_translate.html
pub(crate) fn translate(src: &Dataset, path: &CStr, options: TranslateOptions) -> Result<Dataset> {
    // SAFETY: source, path and options handles remain valid throughout this synchronous call.
    let dataset_out = unsafe {
        GDALTranslate(
            path.as_ptr(),
            src.c_dataset(),
            options.c_options,
            null_mut(),
        )
    };

    if dataset_out.is_null() {
        return Err(last_null_pointer_err("GDALTranslate"));
    }

    // SAFETY: the result is non-null and no other Rust wrapper retains ownership.
    let result = unsafe { Dataset::from_c_dataset(dataset_out) };

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{TranslateOptions, translate};
    use crate::gdal_ext::ffi;
    use crate::raster::translate_to_path_with_progress;
    use gdal::{Dataset, DriverManager};
    use tempfile::tempdir;

    fn create_test_geotiff(path: &std::path::Path) {
        let driver =
            DriverManager::get_driver_by_name("GTiff").expect("GTiff driver should be available");
        let dataset = driver
            .create_with_band_type::<u8, _>(path, 4, 4, 1)
            .expect("test dataset should be created");
        dataset
            .rasterband(1)
            .expect("test band")
            .fill(17., None)
            .expect("test pixels");
        dataset.close().expect("test dataset should close");
    }

    #[test]
    fn test_translate() -> gdal::errors::Result<()> {
        let tempdir = tempdir().expect("tempdir should be created");
        let src = tempdir.path().join("translate-source.tif");
        let out = tempdir.path().join("translate-output.tif");
        create_test_geotiff(&src);

        let dataset = &Dataset::open(&src).expect("fixture should be readable");
        let options = TranslateOptions::try_new(std::iter::empty::<&str>())?;
        translate(dataset, &ffi::path_to_c_string(&out)?, options)?.close()?;
        let output = Dataset::open(&out)?;
        assert_eq!(output.driver().short_name(), "GTiff");
        assert_eq!(output.raster_size(), (4, 4));
        assert_eq!(
            output.rasterband(1)?.read_band_as::<u8>()?.data(),
            &[17; 16]
        );
        Ok(())
    }

    #[test]
    fn test_translate_with_progress_reports_completion() {
        let tempdir = tempdir().expect("tempdir should be created");
        let src = tempdir.path().join("translate-progress-source.tif");
        let out = tempdir.path().join("translate-progress-output.tif");
        create_test_geotiff(&src);

        let dataset = &Dataset::open(&src).expect("fixture should be readable");
        let mut fractions = Vec::new();

        translate_to_path_with_progress(dataset, &out, Vec::new(), |progress| {
            fractions.push(progress.fraction);
            true
        })
        .expect("translation should succeed")
        .close()
        .expect("translated output should close");

        assert!(
            !fractions.is_empty(),
            "expected progress callback to be invoked"
        );
        assert!(
            fractions.iter().any(|fraction| *fraction >= 0.99),
            "expected progress to reach completion, got {fractions:?}"
        );
    }
}
