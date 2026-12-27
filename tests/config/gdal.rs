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

#[test]
fn parallel_worker_protects_direct_and_nested_reads() -> anyhow::Result<()> {
    use std::{env, process::Command, thread, time::Duration};

    // The worker policy is process-wide and must never leak into other tests.
    const CHILD: &str = "SPATIAL_CORE_TEST_PARALLEL_WORKER";
    if env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("options.ini");
        std::fs::write(
            &file,
            "[configoptions]\nSPATIALITE_LOAD=YES\nGDAL_XML_VALIDATION=NO\nGDAL_HTTP_MAX_RETRY=7\n",
        )?;
        let output = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "parallel_worker_protects_direct_and_nested_reads",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("GDAL_CONFIG_FILE", &file)
            .env_remove("SPATIALITE_LOAD")
            .env_remove("GDAL_XML_VALIDATION")
            .env_remove("GDAL_HTTP_MAX_RETRY")
            .output()?;
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("worker completed"),
            "{output:?}"
        );
        return Ok(());
    }

    thread::spawn(|| {
        thread::sleep(Duration::from_secs(30));
        eprintln!("parallel GDAL worker timed out");
        std::process::exit(1);
    });
    let file = std::path::PathBuf::from(env::var_os("GDAL_CONFIG_FILE").unwrap());
    let options = GdalOptions::default()
        .set("SPATIALITE_LOAD", "YES")?
        .set("GDAL_XML_VALIDATION", "NO")?
        .set("GDAL_HTTP_TIMEOUT", "17")?;

    config::set_thread_local_config_option("SPATIALITE_LOAD", "YES")?;
    assert!(
        gdal_config::configure_parallel_worker()
            .unwrap_err()
            .is_invalid_option()
    );
    config::clear_thread_local_config_option("SPATIALITE_LOAD")?;
    gdal_config::configure_parallel_worker()?;
    // First driver registration can load GDAL_CONFIG_FILE behind our back.
    gdal::DriverManager::count();
    assert_eq!(config::get_config_option("GDAL_HTTP_MAX_RETRY", "")?, "7");
    assert_eq!(config::get_config_option("SPATIALITE_LOAD", "")?, "NO");
    assert_eq!(config::get_config_option("GDAL_XML_VALIDATION", "")?, "YES");
    gdal_config::load_config_file(&file, true)?;
    for (key, value) in [("spatialite_load", "YES"), ("GDAL_XML_VALIDATION", "NO")] {
        assert!(
            GdalOptions::default()
                .set(key, value)
                .unwrap_err()
                .is_invalid_option()
        );
        assert!(
            gdal_config::apply_gdal_options(&[(key, value)])
                .unwrap_err()
                .is_invalid_option()
        );
    }
    assert_eq!(config::get_config_option("SPATIALITE_LOAD", "")?, "NO");
    assert_eq!(config::get_config_option("GDAL_XML_VALIDATION", "")?, "YES");
    read_in_parallel(tempfile::tempdir()?.path(), options)?;
    println!("worker completed");
    Ok(())
}

fn read_in_parallel(dir: &std::path::Path, options: GdalOptions) -> anyhow::Result<()> {
    use spatial_core::{
        operation::Control,
        vector::{Info, ScanMode, Translate},
    };
    use std::{fs, ops::ControlFlow, sync::Barrier, thread};

    let src = dir.join("points.geojson");
    fs::write(
        &src,
        r#"{"type":"FeatureCollection","name":"points","features":[{"type":"Feature","properties":{"name":"p"},"geometry":{"type":"Point","coordinates":[10,20]}}]}"#,
    )?;
    let gpkg = dir.join("points.gpkg");
    let _ = Translate::new(&src, &gpkg).driver("GPKG").run()?;
    fs::copy(&gpkg, dir.join("inner.gpkg"))?;
    let vrt = dir.join("points.vrt");
    fs::write(
        &vrt,
        r#"<OGRVRTDataSource><OGRVRTLayer name="points"><SrcDataSource relativeToVRT="1">inner.gpkg</SrcDataSource></OGRVRTLayer></OGRVRTDataSource>"#,
    )?;

    let barrier = Barrier::new(2);
    let read = |path: &std::path::Path, driver: &str| -> anyhow::Result<()> {
        assert_eq!(config::get_config_option("SPATIALITE_LOAD", "")?, "NO");
        config::set_thread_local_config_option("GDAL_XML_VALIDATION", "NO")?;
        let mut seen = false;
        let mut progress = |_: &_| {
            if !seen {
                // Both dataset handles must be live at once.
                barrier.wait();
                seen = true;
                assert_eq!(
                    config::get_config_option("SPATIALITE_LOAD", "").unwrap(),
                    "NO"
                );
                assert_eq!(
                    config::get_config_option("GDAL_XML_VALIDATION", "").unwrap(),
                    "YES"
                );
                assert_eq!(
                    config::get_config_option("GDAL_HTTP_TIMEOUT", "").unwrap(),
                    "17"
                );
            }
            ControlFlow::Continue(())
        };
        let info = Info::new(path)
            .gdal_options(options.clone())
            .feature_count(ScanMode::Exact)
            .extent(ScanMode::Exact)
            .run_with(&mut Control::default().on_progress(&mut progress))?;
        assert!(seen);
        assert_eq!(info.value().driver, driver);
        let layer = &info.value().layers[0];
        assert_eq!(layer.feature_count, Some(1));
        assert_eq!(layer.extent, Some([10., 20., 10., 20.]));
        assert_eq!(
            config::get_thread_local_config_option("GDAL_XML_VALIDATION", "")?,
            "NO"
        );
        Ok(())
    };
    thread::scope(|scope| {
        let left = scope.spawn(|| read(&vrt, "OGR_VRT"));
        let right = scope.spawn(|| read(&gpkg, "GPKG"));
        left.join().unwrap()?;
        right.join().unwrap()
    })
}
