mod builders;
mod maintenance;
mod refresh;
mod storage;

pub use builders::{BuildOverviews, ClearOverviews, RefreshOverviews};
pub use storage::OverviewStorage;

use super::Resampling;

fn resampling(value: Resampling) -> &'static str {
    if value == Resampling::Nearest {
        "nearest"
    } else {
        value.name()
    }
}

#[cfg(test)]
mod tests {
    use super::storage::sidecar;
    use super::*;
    #[cfg(gdal_3_12)]
    use crate::config::gdal::GdalOptions;
    use crate::{
        dataset::{Kind, Source},
        operation::{Control, ErrorKind, OutputState},
    };
    use gdal::{Dataset, Metadata};
    #[cfg(gdal_3_12)]
    use std::path::Path;

    #[test]
    #[cfg(gdal_3_12)]
    fn regional_refresh_preserves_alpha_masks_and_palette_colors() -> anyhow::Result<()> {
        use gdal::raster::{
            Buffer, ColorEntry, ColorInterpretation as Color, ColorTable, PaletteInterpretation,
        };
        let dir = tempfile::tempdir()?;
        let (w, h) = (55, 37);
        for storage in [OverviewStorage::Internal, OverviewStorage::External] {
            for palette in [false, true] {
                for method in [
                    Resampling::Average,
                    Resampling::Bilinear,
                    Resampling::Mode,
                    Resampling::Rms,
                ] {
                    let path = dir
                        .path()
                        .join(format!("{storage:?}-{palette}-{method:?}.tif"));
                    let native = dir
                        .path()
                        .join(format!("ref-{storage:?}-{palette}-{method:?}.tif"));
                    let bands = if palette { 1 } else { 4 };
                    let create = |p: &Path, changed| -> anyhow::Result<()> {
                        let mut ds = gdal::DriverManager::get_driver_by_name("GTiff")?
                            .create_with_band_type::<u8, _>(p, w, h, bands)?;
                        ds.set_geo_transform(&[0., 1., 0., h as f64, 0., -1.])?;
                        if palette {
                            let mut table = ColorTable::new(PaletteInterpretation::Rgba);
                            for (i, (r, g, b)) in
                                [(0, 0, 255), (0, 255, 2), (255, 0, 4), (123, 96, 5)]
                                    .into_iter()
                                    .enumerate()
                            {
                                table.set_color_entry(i as u16, &ColorEntry::rgba(r, g, b, 255));
                            }
                            ds.rasterband(1)?.set_color_table(&table);
                        } else {
                            for (i, color) in [
                                Color::RedBand,
                                Color::GreenBand,
                                Color::BlueBand,
                                Color::AlphaBand,
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                ds.rasterband(i + 1)?.set_color_interpretation(color)?;
                            }
                        }
                        for n in 1..=bands {
                            if changed {
                                let pixels = (0..w * h)
                                    .map(|i| {
                                        let (x, y) = (i % w, i / w);
                                        if palette {
                                            ((x * 13 + y * 7 + (x * y) % 17) % 4) as u8
                                        } else if n == 4 {
                                            if (x + y) % 3 == 0 { 0 } else { 255 }
                                        } else {
                                            ((x * 17 + y * 11 + n * 13) % 201 + 1) as u8
                                        }
                                    })
                                    .collect();
                                ds.rasterband(n)?.write(
                                    (0, 0),
                                    (w, h),
                                    &mut Buffer::new((w, h), pixels),
                                )?;
                            } else {
                                ds.rasterband(n)?
                                    .fill(if n == 4 { 255. } else { 2. }, None)?;
                            }
                        }
                        ds.close()?;
                        Ok(())
                    };
                    create(&path, false)?;
                    create(&native, true)?;
                    let _ = BuildOverviews::new(&path)
                        .levels([3, 5])
                        .storage(storage)
                        .run()?;
                    let source = Dataset::open(&native)?;
                    let update = Source::new(&path).open_update(Kind::Raster)?;
                    for n in 1..=bands {
                        update.rasterband(n)?.write(
                            (0, 0),
                            (w, h),
                            &mut source.rasterband(n)?.read_band_as::<u8>()?,
                        )?;
                    }
                    update.close()?;
                    source.close()?;
                    let mut d = if storage == OverviewStorage::External {
                        Dataset::open(&native)?
                    } else {
                        Source::new(&native).open_update(Kind::Raster)?
                    };
                    d.build_overviews(resampling(method), &[5], &[])?;
                    d.close()?;
                    let _ = RefreshOverviews::new(&path)
                        .levels([5])
                        .region([13., 9., 39., 29.])
                        .resampling(method)
                        .storage(storage)
                        .run()?;
                    let (observed, reference) = (Dataset::open(&path)?, Dataset::open(&native)?);
                    for n in 1..=bands {
                        let old = if n == 4 { 255 } else { 2 };
                        let band = observed.rasterband(n)?;
                        assert_eq!(band.overview_count()?, 2);
                        assert!(
                            band.overview(0)?
                                .read_band_as::<u8>()?
                                .data()
                                .iter()
                                .all(|&v| v == old)
                        );
                        let actual = band.overview(1)?.read_band_as::<u8>()?;
                        let correct = reference.rasterband(n)?.overview(0)?.read_band_as::<u8>()?;
                        let (dw, dh) = actual.shape();
                        for i in 0..dw * dh {
                            let inside = (13 * dw / w..(39 * dw).div_ceil(w)).contains(&(i % dw))
                                && (8 * dh / h..(28 * dh).div_ceil(h)).contains(&(i / dw));
                            assert_eq!(
                                actual.data()[i],
                                if inside { correct.data()[i] } else { old },
                                "{storage:?} palette={palette} {method:?} band {n} pixel {i}"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn internal_refresh_refuses_custom_external_overview_storage() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("base.tif");
        let custom = dir.path().join("custom-overview.tif");
        super::super::test_support::fixture(&base, 8, 8, &[3u8; 64])?;
        super::super::test_support::fixture(&custom, 4, 4, &[7u8; 16])?;
        let mut ds = Source::new(&base).open_update(Kind::Raster)?;
        ds.set_metadata_item("OVERVIEW_FILE", custom.to_str().unwrap(), "OVERVIEWS")?;
        ds.close()?;
        assert_eq!(Dataset::open(&base)?.rasterband(1)?.overview_count()?, 1);
        let before = (std::fs::read(&base)?, std::fs::read(&custom)?);
        let error = RefreshOverviews::new(&base)
            .storage(OverviewStorage::Internal)
            .run()
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert_eq!(error.output_state(), OutputState::NotModified);
        assert_eq!(before, (std::fs::read(&base)?, std::fs::read(&custom)?));
        Ok(())
    }

    #[test]
    fn refresh_refuses_an_unrelated_vrt_overview_before_opening_for_update() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let vrt = dir.path().join("base.vrt");
        let victim = dir.path().join("referenced.tif");
        let owned = sidecar(&vrt, ".ovr");
        super::super::test_support::fixture(&victim, 4, 4, &[7u8; 16])?;
        super::super::test_support::fixture(&owned, 4, 4, &[3u8; 16])?;
        std::fs::write(
            &vrt,
            r#"<VRTDataset rasterXSize="8" rasterYSize="8"><VRTRasterBand dataType="Byte" band="1"><Overview><SourceFilename relativeToVRT="1">referenced.tif</SourceFilename><SourceBand>1</SourceBand></Overview></VRTRasterBand></VRTDataset>"#,
        )?;
        let original = (std::fs::read(&victim)?, std::fs::read(&owned)?);
        let error = RefreshOverviews::new(&vrt).run().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert_eq!(error.output_state(), OutputState::NotModified);
        assert_eq!(original, (std::fs::read(&victim)?, std::fs::read(&owned)?));
        Ok(())
    }

    #[test]
    #[cfg(gdal_3_12)]
    fn refresh_updates_only_requested_mask_and_data_slots() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for (storage, internal_mask) in [
            (OverviewStorage::Internal, "YES"),
            (OverviewStorage::Internal, "NO"),
            (OverviewStorage::External, "NO"),
            (OverviewStorage::External, "YES"),
        ] {
            let config = GdalOptions::default().set("GDAL_TIFF_INTERNAL_MASK", internal_mask)?;
            let _scope = config.enter();
            let path = dir.path().join(format!("{storage:?}-{internal_mask}.tif"));
            let mut ds = gdal::DriverManager::get_driver_by_name("GTiff")?
                .create_with_band_type::<u8, _>(&path, 16, 16, 2)?;
            ds.set_geo_transform(&[0., 1., 0., 16., 0., -1.])?;
            for n in 1..=2 {
                ds.rasterband(n)?.fill(n as f64, None)?;
            }
            ds.rasterband(1)?.create_mask_band(true)?;
            ds.rasterband(1)?.open_mask_band()?.fill(255., None)?;
            ds.close()?;
            let _ = BuildOverviews::new(&path)
                .levels([2, 4])
                .storage(storage)
                .run()?;
            let ds = Source::new(&path).open_update(Kind::Raster)?;
            for n in 1..=2 {
                ds.rasterband(n)?.fill((n + 10) as f64, None)?;
            }
            ds.rasterband(1)?.open_mask_band()?.fill(0., None)?;
            ds.close()?;
            let _ = RefreshOverviews::new(&path)
                .levels([4])
                .storage(storage)
                .region([0., 8., 8., 16.])
                .run()?;
            let ds = Dataset::open(&path)?;
            for n in 1..=2 {
                let band = ds.rasterband(n)?;
                assert_eq!(band.overview_count()?, 2);
                let untouched = band.overview(0)?;
                let updated = band.overview(1)?;
                assert!(
                    untouched
                        .read_band_as::<u8>()?
                        .data()
                        .iter()
                        .all(|&v| v == n as u8)
                );
                let values = updated.read_band_as::<u8>()?;
                assert_eq!(values.data()[0], (n + 10) as u8);
                assert_eq!(values.data()[15], n as u8);
                let stored_mask = band.open_mask_band()?.overview_count()? != 0;
                assert_eq!(
                    stored_mask,
                    storage != OverviewStorage::External || internal_mask != "YES"
                );
                if stored_mask {
                    let mask = band.open_mask_band()?.overview(1)?.read_band_as::<u8>()?;
                    assert_eq!(mask.data()[0], 0, "{storage:?}/{internal_mask}/band{n}");
                    assert_eq!(mask.data()[15], 255);
                    if !updated.mask_flags()?.is_all_valid() {
                        assert_eq!(
                            updated.open_mask_band()?.read_band_as::<u8>()?.data(),
                            mask.data()
                        );
                    }
                    assert!(
                        band.open_mask_band()?
                            .overview(0)?
                            .read_band_as::<u8>()?
                            .data()
                            .iter()
                            .all(|&v| v == 255)
                    );
                }
            }
            ds.close()?;
        }
        Ok(())
    }

    #[test]
    #[cfg(gdal_3_12)]
    fn regional_native_sampling_matches_full_reference_on_fractional_grids() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = GdalOptions::default().set("CPL_TMPDIR", dir.path().to_str().unwrap())?;
        let (w, h) = (55usize, 37usize);
        for method in [
            Resampling::Nearest,
            Resampling::Average,
            Resampling::Bilinear,
            Resampling::Cubic,
            Resampling::CubicSpline,
            Resampling::Lanczos,
            Resampling::Mode,
            Resampling::Rms,
        ] {
            let path = dir.path().join(format!("partial-{method:?}.tif"));
            let full = dir.path().join(format!("full-{method:?}.tif"));
            super::super::test_support::fixture(&path, w, h, &vec![0u8; w * h])?;
            let _ = BuildOverviews::new(&path).levels([3]).run()?;
            let pixels = (0..w * h)
                .map(|i| ((i % w * 17 + i / w * 31) % 202 + 1) as u8)
                .collect::<Vec<_>>();
            super::super::test_support::fixture(&full, w, h, &pixels)?;
            let _ = BuildOverviews::new(&full)
                .levels([3])
                .resampling(method)
                .run()?;
            let ds = Source::new(&path).open_update(Kind::Raster)?;
            ds.rasterband(1)?.write(
                (0, 0),
                (w, h),
                &mut gdal::raster::Buffer::new((w, h), pixels),
            )?;
            ds.close()?;
            let _ = RefreshOverviews::new(&path)
                .levels([3])
                .resampling(method)
                .gdal_options(cfg.clone())
                .region([8., 14., 32., 32.])
                .run()?;
            let ds = Dataset::open(&path)?;
            let reference = Dataset::open(&full)?;
            let values = ds.rasterband(1)?.overview(0)?.read_band_as::<u8>()?;
            let full = reference.rasterband(1)?.overview(0)?.read_band_as::<u8>()?;
            let (dw, dh) = values.shape();
            for y in 0..dh {
                for x in 0..dw {
                    let inside = (8 * dw / w..(32 * dw).div_ceil(w)).contains(&x)
                        && (5 * dh / h..(23 * dh).div_ceil(h)).contains(&y);
                    assert_eq!(
                        values.data()[y * dw + x],
                        if inside { full.data()[y * dw + x] } else { 0 },
                        "{method:?}/{x}/{y}"
                    );
                }
            }
        }
        assert!(!std::fs::read_dir(dir.path())?.any(|f| f.is_ok_and(|f| f.path().is_dir())));
        Ok(())
    }

    #[test]
    #[cfg(gdal_3_12)]
    fn regional_refresh_does_not_read_a_distant_missing_vrt_tile() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let valid = dir.path().join("valid.tif");
        super::super::test_support::fixture(
            &valid,
            128,
            128,
            &(0..128 * 128).map(|i| (i % 4) as u8).collect::<Vec<_>>(),
        )?;
        let tile = |file, off| {
            format!(
                r#"<SimpleSource><SourceFilename relativeToVRT="1">{file}</SourceFilename><SourceBand>1</SourceBand><SourceProperties RasterXSize="128" RasterYSize="128" DataType="Byte" BlockXSize="128" BlockYSize="64"/><SrcRect xOff="0" yOff="0" xSize="128" ySize="128"/><DstRect xOff="{off}" yOff="{off}" xSize="128" ySize="128"/></SimpleSource>"#
            )
        };
        for palette in [false, true] {
            let path = dir.path().join(format!("two-tiles-{palette}.vrt"));
            let table = if palette {
                r#"<ColorInterp>Palette</ColorInterp><ColorTable><Entry c1="0" c2="0" c3="255" c4="255"/><Entry c1="0" c2="255" c3="2" c4="255"/><Entry c1="255" c2="0" c3="4" c4="255"/><Entry c1="123" c2="96" c3="5" c4="255"/></ColorTable>"#
            } else {
                ""
            };
            std::fs::write(
                &path,
                format!(
                    r#"<VRTDataset rasterXSize="8192" rasterYSize="8192"><GeoTransform>0,1,0,8192,0,-1</GeoTransform><VRTRasterBand dataType="Byte" band="1">{table}{}{}</VRTRasterBand></VRTDataset>"#,
                    tile("valid.tif", 0),
                    tile("deliberately-absent.tif", 8064)
                ),
            )?;
            let ds = gdal::DriverManager::get_driver_by_name("GTiff")?
                .create_with_band_type::<u8, _>(sidecar(&path, ".ovr"), 2048, 2048, 1)?;
            ds.close()?;
            let _ = RefreshOverviews::new(&path)
                .resampling(Resampling::Average)
                .region([0., 8128., 64., 8192.])
                .run()?;
            let d = Dataset::open(&path)?;
            let values =
                d.rasterband(1)?
                    .overview(0)?
                    .read_as::<u8>((0, 0), (32, 1), (32, 1), None)?;
            assert_eq!(values.data()[0], if palette { 3 } else { 2 });
            assert_eq!(values.data()[31], 0);
        }
        Ok(())
    }

    #[test]
    fn refresh_keeps_exact_slots_and_updates_pixels() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for storage in [OverviewStorage::Internal, OverviewStorage::External] {
            for (w, h, level) in [
                (5usize, 10usize, 3u32),
                (5, 10, 4),
                (5, 17, 4),
                (1, 17, 3),
                (17, 1, 3),
            ] {
                let path = dir.path().join(format!("{storage:?}-{w}-{h}-{level}.tif"));
                super::super::test_support::fixture(&path, w, h, &vec![1u8; w * h])?;
                let _ = BuildOverviews::new(&path)
                    .storage(storage)
                    .levels([level])
                    .run()?;
                let size = (w.div_ceil(level as usize), h.div_ceil(level as usize));
                for (iteration, region) in [false, false, true, true].into_iter().enumerate() {
                    if region && !cfg!(gdal_3_12) {
                        continue;
                    }
                    let ds = Source::new(&path).open_update(Kind::Raster)?;
                    let new = iteration as u8 + 2;
                    ds.rasterband(1)?.fill(f64::from(new), None)?;
                    ds.close()?;
                    let mut refresh = RefreshOverviews::new(&path).storage(storage);
                    if iteration % 2 == 1 {
                        refresh = refresh.levels([level]);
                    }
                    if region {
                        refresh =
                            refresh.region([0., (h / 2) as f64, (w.div_ceil(2)) as f64, h as f64]);
                    }
                    let _ = refresh.run()?;
                    let ds = gdal::Dataset::open(&path)?;
                    let band = ds.rasterband(1)?;
                    assert_eq!(band.overview_count()?, 1, "{path:?}, iteration {iteration}");
                    let overview = band.overview(0)?;
                    assert_eq!(overview.size(), size);
                    let values = overview.read_band_as::<u8>()?;
                    assert_eq!(values.data()[0], new);
                    assert_eq!(values.data().last(), Some(if region { &3 } else { &new }));
                    ds.close()?;
                }
                let before = std::fs::read(if storage == OverviewStorage::Internal {
                    path.clone()
                } else {
                    sidecar(&path, ".ovr")
                })?;
                let error = RefreshOverviews::new(&path)
                    .storage(storage)
                    .levels([2])
                    .run()
                    .unwrap_err();
                assert_eq!(error.output_state(), OutputState::NotModified);
                assert_eq!(
                    before,
                    std::fs::read(if storage == OverviewStorage::Internal {
                        path
                    } else {
                        sidecar(&path, ".ovr")
                    })?
                );
            }
        }
        Ok(())
    }
    #[test]
    fn maintenance_refuses_overview_views_and_reports_partial_cancellation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("base.tif");
        super::super::test_support::fixture(&path, 64, 64, &vec![1u8; 4096])?;
        let before = std::fs::read(&path)?;
        let error = BuildOverviews::new(Source::new(&path).open_option("OVERVIEW_LEVEL", "0"))
            .levels([2])
            .run()
            .unwrap_err();
        assert_eq!(error.output_state(), OutputState::NotModified);
        let mut calls = 0;
        let mut callback = |_: &crate::operation::Progress| {
            calls += 1;
            if calls > 1 {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        };
        let error = BuildOverviews::new(&path)
            .levels([2, 4])
            .run_with(&mut Control::default().on_progress(&mut callback))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Cancelled);
        assert_eq!(error.output_state(), OutputState::MayHaveChanged);
        assert_eq!(std::fs::read(&path)?, before);
        let _ = BuildOverviews::new(&path).levels([2, 4]).run()?;
        assert_eq!(
            super::super::Info::new(&path).run()?.value().bands[0]
                .overviews
                .len(),
            2
        );
        Ok(())
    }
    #[test]
    #[cfg(gdal_3_12)]
    fn regional_refresh_only_updates_requested_pixels_and_cog_is_protected() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("regional.tif");
        super::super::test_support::fixture(&path, 16, 16, &[1u8; 256])?;
        let _ = BuildOverviews::new(&path)
            .levels([2])
            .resampling(Resampling::Average)
            .run()?;
        let ds = gdal::Dataset::open_ex(
            &path,
            gdal::DatasetOptions {
                open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
                ..Default::default()
            },
        )?;
        ds.rasterband(1)?.write(
            (0, 0),
            (2, 2),
            &mut gdal::raster::Buffer::new((2, 2), vec![9u8; 4]),
        )?;
        ds.rasterband(1)?.write(
            (14, 14),
            (2, 2),
            &mut gdal::raster::Buffer::new((2, 2), vec![13u8; 4]),
        )?;
        ds.close()?;
        let _ = RefreshOverviews::new(&path)
            .region([0., 12., 4., 16.])
            .resampling(Resampling::Average)
            .run()?;
        let ds = gdal::Dataset::open(&path)?;
        let values = ds.rasterband(1)?.overview(0)?.read_band_as::<u8>()?;
        assert_eq!(values.data()[0], 9);
        assert_eq!(values.data()[63], 1);
        ds.close()?;
        let cog = dir.path().join("cog.tif");
        let _ = super::super::Translate::new(&path, &cog)
            .driver("COG")
            .run()?;
        let before = std::fs::read(&cog)?;
        let error = BuildOverviews::new(&cog)
            .storage(OverviewStorage::Internal)
            .levels([2])
            .run()
            .unwrap_err();
        assert_eq!(error.output_state(), OutputState::NotModified);
        assert_eq!(std::fs::read(&cog)?, before);
        Ok(())
    }
    #[test]
    fn external_and_internal_lifecycle_and_alias_protection() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for storage in [OverviewStorage::External, OverviewStorage::Internal] {
            let path = dir.path().join(format!("{storage:?}.tif"));
            super::super::test_support::fixture(&path, 16, 16, &vec![7u8; 256])?;
            let before = std::fs::read(&path)?;
            let _ = BuildOverviews::new(&path)
                .storage(storage)
                .levels([2, 4])
                .resampling(Resampling::Average)
                .run()?;
            let result = super::super::Info::new(&path).run()?;
            assert_eq!(result.value().bands[0].overviews, [(8, 8), (4, 4)]);
            if storage == OverviewStorage::External {
                assert_eq!(std::fs::read(&path)?, before);
                assert!(sidecar(&path, ".ovr").exists());
            }
            let _ = RefreshOverviews::new(&path).storage(storage).run()?;
            let _ = ClearOverviews::new(&path).storage(storage).run()?;
            assert!(
                super::super::Info::new(&path).run()?.value().bands[0]
                    .overviews
                    .is_empty()
            );
        }
        let plain = dir.path().join("plain.tif");
        super::super::test_support::fixture(&plain, 16, 16, &[3u8; 256])?;
        let vrt = dir.path().join("plain.vrt");
        let _ = super::super::Translate::new(&plain, &vrt)
            .driver("VRT")
            .run()?;
        let before = std::fs::read(&plain)?;
        let _ = BuildOverviews::new(&vrt).levels([2, 4]).run()?;
        assert_eq!(
            super::super::Info::new(&vrt).run()?.value().bands[0].overviews,
            [(8, 8), (4, 4)]
        );
        let _ = ClearOverviews::new(&vrt).run()?;
        assert_eq!(std::fs::read(&plain)?, before);
        #[cfg(unix)]
        {
            let src = dir.path().join("External.tif");
            let alias = sidecar(&src, ".ovr");
            if alias.exists() {
                std::fs::remove_file(&alias)?;
            }
            std::os::unix::fs::symlink(&src, &alias)?;
            let error = BuildOverviews::new(&src).levels([2]).run().unwrap_err();
            assert_eq!(error.output_state(), OutputState::NotModified);
        }
        Ok(())
    }
}
