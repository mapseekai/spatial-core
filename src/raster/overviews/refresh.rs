use super::{has_stored_mask, resampling, sidecar, verify_external_slots};
use crate::{
    config::gdal::GdalOptions,
    dataset::{Kind, Source},
    gdal_ext::{
        algorithm::{Algorithm, Argument},
        destination::DatasetDestination,
        execution::{close, supported_version},
        ffi::{checked_gdal_call, last_null_pointer_err},
        progress::ProgressCallbackState,
        query::{self, inspect_error},
        raster::translate::{TranslateOptions, translate},
    },
    operation::{Error, Result, Stage},
    raster::Resampling,
};
use gdal::{Dataset, raster::RasterBand};
use std::{collections::HashSet, ffi::CString};

pub(super) fn region_window(dataset: &Dataset, bounds: [f64; 4]) -> Result<[usize; 4]> {
    if supported_version()? < 3_120_000 {
        return Err(Error::unsupported(
            "regional overview refresh requires GDAL 3.12 or later",
        ));
    }
    let gt = dataset.geo_transform().map_err(inspect_error)?;
    if gt[2] != 0. || gt[4] != 0. || gt[1] == 0. || gt[5] == 0. || !gt.iter().all(|v| v.is_finite())
    {
        return Err(Error::unsupported(
            "regional overview refresh requires a non-rotated invertible affine grid",
        ));
    }
    let (width, height) = dataset.raster_size();
    let interval = |min, max, origin, scale, size: usize| {
        let a: f64 = (min - origin) / scale;
        let b: f64 = (max - origin) / scale;
        (
            (a.min(b) + 1e-8).floor().clamp(0., size as f64) as usize,
            (a.max(b) - 1e-8).ceil().clamp(0., size as f64) as usize,
        )
    };
    let (x0, x1) = interval(bounds[0], bounds[2], gt[0], gt[1], width);
    let (y0, y1) = interval(bounds[1], bounds[3], gt[3], gt[5], height);
    Ok([x0, y0, x1, y1])
}

pub(super) fn refresh_slots(
    input: &Dataset,
    external: Option<&Dataset>,
    masks: Option<&Dataset>,
    slots: &[usize],
    region: Option<[usize; 4]>,
    method: Resampling,
    progress: &mut ProgressCallbackState<'_>,
) -> Result<()> {
    let method = resampling(method);
    fn slot_band(ds: &Dataset, n: usize, slot: usize) -> Result<RasterBand<'_>> {
        let b = ds.rasterband(n).map_err(inspect_error)?;
        if slot == 0 {
            Ok(b)
        } else {
            b.overview(slot - 1).map_err(inspect_error)
        }
    }
    let mut seen_masks = HashSet::new();
    for n in 1..=input.raster_count() {
        let src = input.rasterband(n).map_err(inspect_error)?;
        let mask = if has_stored_mask(&src)? {
            let mask = src.open_mask_band().map_err(inspect_error)?;
            // SAFETY: the input owns the mask throughout this operation; shared masks need only one refresh.
            seen_masks
                .insert(unsafe { mask.c_rasterband() })
                .then_some(mask)
        } else {
            None
        };
        for &slot in slots {
            let existing = src.overview(slot).map_err(inspect_error)?;
            let dest = if let Some(e) = external {
                slot_band(e, n, slot)?
            } else {
                existing
            };
            refresh_band(input, &n.to_string(), &src, &dest, region, method, progress)?;
            if let Some(mask) = &mask {
                let output = if let Some(masks) = masks {
                    let root = mask.overview(0).map_err(inspect_error)?;
                    // SAFETY: the root is a verified physical band of the external mask sidecar.
                    let number =
                        unsafe { gdal_sys::GDALGetBandNumber(root.c_rasterband()) } as usize;
                    slot_band(masks, number, slot)?
                } else {
                    mask.overview(slot).map_err(inspect_error)?
                };
                refresh_band(
                    input,
                    &format!("mask,{n}"),
                    mask,
                    &output,
                    region,
                    method,
                    progress,
                )?;
            }
        }
    }
    Ok(())
}

fn with_dataset(
    dataset: Dataset,
    stage: Stage,
    work: impl FnOnce(&Dataset) -> Result<()>,
) -> Result<()> {
    let mut failure = work(&dataset).err();
    close(Some(dataset), stage, &mut failure);
    failure.map_or(Ok(()), Err)
}

fn refresh_band(
    input: &Dataset,
    selection: &str,
    src: &RasterBand<'_>,
    dest: &RasterBand<'_>,
    region: Option<[usize; 4]>,
    method: &str,
    progress: &mut ProgressCallbackState<'_>,
) -> Result<()> {
    let (sw, sh) = src.size();
    let (dw, dh) = dest.size();
    let Some([x0, y0, x1, y1]) = region else {
        return regenerate(src, dest, method, progress);
    };
    // Use the same pixel window rounding as GDAL's regional overview algorithm.
    let start =
        |i: usize, d: usize, s: usize| (i as f64 / s as f64 * d as f64 + 1e-8).floor() as usize;
    let end = |i: usize, d: usize, s: usize| {
        ((i as f64 / s as f64 * d as f64 - 1e-8).ceil() as usize).min(d)
    };
    let window = [
        start(x0, dw, sw),
        start(y0, dh, sh),
        end(x1, dw, sw),
        end(y1, dh, sh),
    ];
    if window[0] >= window[2] || window[1] >= window[3] {
        return Ok(());
    }
    if window == [0, 0, dw, dh] {
        return regenerate(src, dest, method, progress);
    }
    let mut args = vec!["-of", "VRT", "-b", selection, "-ovr", "NONE"];
    let mask_arg = format!("mask,{selection}");
    if selection.starts_with("mask,") {
        args.extend(["-a_nodata", "0"]);
    } else if !src.mask_flags().map_err(inspect_error)?.is_all_valid() {
        // Selecting an RGB band alone would otherwise lose a sibling alpha band's validity.
        args.extend(["-mask", &mask_arg]);
    }
    if src.color_interpretation() == gdal::raster::ColorInterpretation::PaletteIndex
        && matches!(method, "average" | "rms" | "mode")
        && src.color_table().is_some()
    {
        // A composed VRT must apply its own palette, not forward resampling to an unpaletted child.
        let _band_io = GdalOptions::default()
            .set("GDAL_FORCE_CACHING", "YES")
            .expect("static option")
            .enter();
        // Single-band RasterIO uses colors; the regional multiband kernel averages raw indexes.
        let (width, height) = (dw.to_string(), dh.to_string());
        args.extend(["-outsize", &width, &height, "-r", method]);
        let proxy = translate(
            input,
            DatasetDestination::path("").map_err(inspect_error)?,
            Some(TranslateOptions::new(args).map_err(inspect_error)?),
        )
        .map_err(|e| Error::native(Stage::Execute, e))?;
        return with_dataset(proxy, Stage::CloseSource, |ds| {
            copy_window(
                &ds.rasterband(1).map_err(inspect_error)?,
                dest,
                window,
                progress,
            )
        });
    }
    let configured = gdal::config::get_config_option("CPL_TMPDIR", "").map_err(inspect_error)?;
    let scratch = if configured.is_empty() {
        tempfile::tempdir()
    } else {
        tempfile::tempdir_in(configured)
    }
    .map_err(|e| Error::invalid("cannot create temporary overview storage").with_source(e))?;
    let vrt = scratch.path().join("source.vrt");
    let staged = sidecar(&vrt, ".ovr");
    // Native regional refresh addresses levels by a rounded factor; a private single-slot view makes it unambiguous.
    let path = crate::dataset::local_name(&staged)?;
    let options = gdal::raster::RasterCreationOptions::from_iter([
        "TILED=YES",
        "SPARSE_OK=YES",
        "BIGTIFF=IF_SAFER",
    ]);
    let driver = gdal::DriverManager::get_driver_by_name("GTiff").map_err(inspect_error)?;
    // SAFETY: the driver, name and options live for this call; the dimensions and type come from a live GDAL band.
    let raw = unsafe {
        gdal_sys::GDALCreate(
            driver.c_driver(),
            path.as_ptr(),
            dw as i32,
            dh as i32,
            1,
            gdal_sys::GDALGetRasterDataType(dest.c_rasterband()),
            options.as_ptr(),
        )
    };
    if raw.is_null() {
        return Err(Error::native(
            Stage::Execute,
            last_null_pointer_err("GDALCreate(temporary overview)"),
        ));
    }
    // SAFETY: GDALCreate transferred this fresh dataset to us.
    let stage = unsafe { Dataset::from_c_dataset(raw) };
    with_dataset(stage, Stage::CloseOutput, |_| Ok(()))?;
    args.extend(["-a_gt", "0", "1", "0", "0", "0", "1"]);
    let opts = TranslateOptions::new(args).map_err(inspect_error)?;
    let proxy = translate(
        input,
        DatasetDestination::path(&vrt).map_err(inspect_error)?,
        Some(opts),
    )
    .map_err(|e| Error::native(Stage::Execute, e))?;
    with_dataset(proxy, Stage::CloseOutput, |_| Ok(()))?;
    with_dataset(
        Source::new(&vrt).open_update(Kind::Raster)?,
        Stage::CloseOutput,
        |proxy| {
            let band = proxy.rasterband(1).map_err(inspect_error)?;
            if band.overview_count().map_err(inspect_error)? != 1
                || band.overview(0).map_err(inspect_error)?.size() != (dw, dh)
            {
                return Err(Error::unsupported(
                    "regional overview view has ambiguous levels",
                ));
            }
            verify_external_slots(proxy, &staged, &[0], false)?;
            let mut algorithm = Algorithm::new(&["raster", "overview", "refresh"])?;
            algorithm.bind("dataset", proxy)?;
            algorithm.set(
                "bbox",
                Argument::Doubles(&[x0 as f64, y0 as f64, x1 as f64, y1 as f64]),
            )?;
            algorithm.set("resampling", Argument::String(method))?;
            algorithm.execute(progress)
        },
    )?;
    with_dataset(
        Source::new(staged).open_kind(Kind::Raster)?,
        Stage::CloseSource,
        |stage| {
            copy_window(
                &stage.rasterband(1).map_err(inspect_error)?,
                dest,
                window,
                progress,
            )
        },
    )
}

#[derive(Debug)]
struct WindowCopyLayout {
    bounds: [i32; 4],
    block: [i32; 2],
    byte_len: usize,
}

fn window_copy_layout(
    [x0, y0, x1, y1]: [usize; 4],
    (bx, by): (usize, usize),
    pixel_bytes: i32,
    (width, height): (usize, usize),
) -> Result<WindowCopyLayout> {
    if x0 >= x1 || y0 >= y1 || x1 > width || y1 > height {
        return Err(Error::invalid(
            "overview copy window is empty or outside the bands",
        ));
    }
    if bx == 0 || by == 0 || pixel_bytes <= 0 {
        return Err(Error::invalid(
            "overview copy requires positive block dimensions and pixel size",
        ));
    }
    let coordinate = |value| {
        i32::try_from(value)
            .map_err(|_| Error::invalid("overview copy coordinates and blocks must fit in i32"))
    };
    let (x0, y0, x1, y1) = (
        coordinate(x0)?,
        coordinate(y0)?,
        coordinate(x1)?,
        coordinate(y1)?,
    );
    let bx = coordinate(bx)?.min(x1 - x0);
    let by = coordinate(by)?.min(y1 - y0);
    let byte_len = (bx as usize)
        .checked_mul(by as usize)
        .and_then(|pixels| pixels.checked_mul(pixel_bytes as usize))
        .filter(|&len| len <= isize::MAX as usize)
        .ok_or_else(|| Error::invalid("overview copy buffer is too large"))?;
    Ok(WindowCopyLayout {
        bounds: [x0, y0, x1, y1],
        block: [bx, by],
        byte_len,
    })
}

fn copy_window(
    src: &RasterBand<'_>,
    dest: &RasterBand<'_>,
    bounds: [usize; 4],
    progress: &mut ProgressCallbackState<'_>,
) -> Result<()> {
    // SAFETY: the band is live, and its native type determines the buffer's pixel size.
    let (dt, bytes) = unsafe {
        let dt = gdal_sys::GDALGetRasterDataType(src.c_rasterband());
        (dt, gdal_sys::GDALGetDataTypeSizeBytes(dt))
    };
    let (sw, sh) = src.size();
    let (dw, dh) = dest.size();
    let WindowCopyLayout {
        bounds: [x0, y0, x1, y1],
        block: [bx, by],
        byte_len,
    } = window_copy_layout(bounds, src.block_size(), bytes, (sw.min(dw), sh.min(dh)))?;
    let mut pixels = Vec::<u8>::new();
    pixels.try_reserve_exact(byte_len).map_err(|error| {
        Error::invalid("cannot allocate overview copy buffer").with_source(error)
    })?;
    pixels.resize(byte_len, 0);
    for y in (y0..y1).step_by(by as usize) {
        let h = (y1 - y).min(by);
        for x in (x0..x1).step_by(bx as usize) {
            let w = (x1 - x).min(bx);
            for (band, rw) in [
                (src, gdal_sys::GDALRWFlag::GF_Read),
                (dest, gdal_sys::GDALRWFlag::GF_Write),
            ] {
                // SAFETY: the checked layout bounds both live bands and reserves a packed block
                // of the buffer type. Each tile is no larger than that block.
                let status = checked_gdal_call(|| unsafe {
                    gdal_sys::GDALRasterIO(
                        band.c_rasterband(),
                        rw,
                        x,
                        y,
                        w,
                        h,
                        pixels.as_mut_ptr().cast(),
                        w,
                        h,
                        dt,
                        0,
                        0,
                    )
                })
                .map_err(|e| Error::native(Stage::Execute, e))?;
                if status != gdal_sys::CPLErr::CE_None {
                    return Err(Error::native(
                        Stage::Execute,
                        last_null_pointer_err("copying overview region"),
                    ));
                }
            }
        }
        query::pulse(
            progress,
            f64::from(y - y0 + h) / f64::from(y1 - y0),
            c"refreshing overview region",
        )?;
    }
    Ok(())
}
fn regenerate(
    src: &RasterBand<'_>,
    dest: &RasterBand<'_>,
    method: &str,
    progress: &mut ProgressCallbackState<'_>,
) -> Result<()> {
    let method = CString::new(method).expect("static resampling");
    // SAFETY: these two band handles and the callback are live throughout this synchronous C call.
    let response = checked_gdal_call(|| unsafe {
        gdal_sys::GDALRegenerateOverviews(
            src.c_rasterband(),
            1,
            &mut dest.c_rasterband(),
            method.as_ptr(),
            progress.native_callback(),
            progress.user_data(),
        )
    });
    query::check_progress(progress)?;
    let status = response.map_err(|e| Error::native(Stage::Execute, e))?;
    if status != gdal_sys::CPLErr::CE_None {
        return Err(Error::native(
            Stage::Execute,
            last_null_pointer_err("GDALRegenerateOverviews"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation::ErrorKind;

    #[test]
    fn overview_copy_rejects_invalid_windows_and_buffer_sizes() {
        let limit = i32::MAX as usize;
        let bounds = [0, 0, limit, limit];
        for (window, block, bytes, band_size) in [
            (bounds, (0, 1), 1, (limit, limit)),
            (bounds, (1, 0), 1, (limit, limit)),
            (bounds, (1, 1), 0, (limit, limit)),
            (bounds, (1, 1), -1, (limit, limit)),
            (bounds, (limit + 1, 1), 1, (limit, limit)),
            (bounds, (limit, limit), 3, (limit, limit)),
            (bounds, (limit, limit), 5, (limit, limit)),
            ([0, 0, limit + 1, 2], (1, 1), 1, (limit + 1, 2)),
            ([0, limit + 1, 2, limit + 2], (1, 1), 1, (2, limit + 2)),
            ([0, 0, 4, 2], (1, 1), 1, (3, 2)),
            ([1, 0, 1, 2], (1, 1), 1, (3, 2)),
            ([0, 2, 2, 1], (1, 1), 1, (3, 2)),
        ] {
            let error = window_copy_layout(window, block, bytes, band_size).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidArgument);
        }
    }

    #[test]
    fn overview_copy_sizes_the_buffer_for_a_small_edge_window() -> Result<()> {
        let limit = i32::MAX as usize;
        let layout = window_copy_layout(
            [limit - 4, limit - 1, limit, limit],
            (limit, limit),
            8,
            (limit, limit),
        )?;
        let end = i32::MAX;
        assert_eq!(layout.bounds, [end - 4, end - 1, end, end]);
        assert_eq!(layout.block, [4, 1]);
        assert_eq!(layout.byte_len, 32);
        Ok(())
    }
}
