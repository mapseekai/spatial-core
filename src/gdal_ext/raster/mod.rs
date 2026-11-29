pub mod translate;
pub(crate) mod warp;

pub mod dem;

pub(crate) mod utility;

pub(crate) fn mask_is_all_valid_or_band_nodata(
    band: &gdal::raster::RasterBand<'_>,
) -> gdal::errors::Result<bool> {
    let flags = band.mask_flags()?;
    Ok(flags.is_all_valid() || (flags.is_nodata() && !flags.is_per_dataset()))
}
