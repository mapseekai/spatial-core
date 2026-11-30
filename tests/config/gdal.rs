//! Regression tests for GDAL configuration validation and process-wide updates.

use gdal::config;
use spatial_core::config::gdal::{self as gdal_config, ConfigError, GdalOptions};
use spatial_core::control::{ErrorCategory, SpatialError};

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
            assert!(matches!(error, ConfigError::InvalidOption(_)));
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

    assert!(matches!(result, Err(ConfigError::InvalidOption(_))));
    assert_eq!(config::get_config_option(APPLIED, "unset")?, "applied");
    assert_eq!(config::get_config_option(SKIPPED, "unset")?, "unset");
    Ok(())
}
