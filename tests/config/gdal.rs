//! Regression tests for GDAL configuration validation and process-wide updates.

use gdal::config;
use spatial_core::config::gdal::{self as gdal_config, GdalOptions};
use spatial_core::control::{ErrorCategory, SpatialError};

#[test]
fn config_files_skip_missing_paths_but_report_probe_errors() -> anyhow::Result<()> {
    use std::{error::Error, io};

    let dir = tempfile::tempdir()?;
    let file = dir.path().join("options.ini");
    gdal_config::load_config_file(&file, false)?;
    std::fs::write(&file, "[configoptions]\n")?;
    gdal_config::load_config_file(&file, false)?;
    let error = gdal_config::load_config_file(&file.join("child"), false).unwrap_err();
    assert!(error.is_file_probe());
    assert_eq!(error.category(), ErrorCategory::Execution);
    let cause = error.source().and_then(|e| e.downcast_ref::<io::Error>());
    assert_eq!(
        cause.map(io::Error::kind),
        Some(io::ErrorKind::NotADirectory)
    );
    Ok(())
}

#[test]
fn option_nul_errors_do_not_retain_input() {
    use std::error::Error;

    let sensitive = "private-option\0value";
    for (key, value) in [
        (sensitive, "value"),
        ("SPATIAL_CORE_TEST_PRIVATE", sensitive),
    ] {
        let worker_error = GdalOptions::default()
            .set(key, value)
            .expect_err("worker options reject NUL");
        let process_error = gdal_config::apply_gdal_options(&[(key, value)])
            .expect_err("process-wide options reject NUL");

        for error in [worker_error, process_error] {
            assert!(error.is_invalid_option());
            assert_eq!(error.category(), ErrorCategory::InvalidInput);
            assert!(error.source().is_none());
            assert!(!format!("{error:?} {error:#?} {error}").contains("private-option"));
        }
    }
}

#[test]
fn process_options_applied_before_an_error_remain_in_effect() -> anyhow::Result<()> {
    const APPLIED: &str = "SPATIAL_CORE_TEST_GDAL_OPTION_APPLIED";
    const SKIPPED: &str = "SPATIAL_CORE_TEST_GDAL_OPTION_SKIPPED";

    let result = gdal_config::apply_gdal_options(&[
        (APPLIED, "applied"),
        ("invalid\0key", "unused"),
        (SKIPPED, "skipped"),
    ]);

    assert!(result.unwrap_err().is_invalid_option());
    assert_eq!(config::get_config_option(APPLIED, "unset")?, "applied");
    assert_eq!(config::get_config_option(SKIPPED, "unset")?, "unset");
    Ok(())
}
