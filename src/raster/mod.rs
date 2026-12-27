//! Raster processing and database-independent window planning.
//!
//! Use this module's top-level builders and [`DemMode`] for typed operations,
//! [`convert`] for low-level operations on GDAL handles, and [`tiling`] for windows.
//! Pixel types use [`gdal::raster::GdalDataType`] directly.
//! Callback payloads are defined by [`crate::operation::Progress`].

pub mod convert;
pub mod tiling;

mod calculate;
mod contour;
pub(crate) mod dem;
mod execute;
mod fill_nodata;
mod info;
mod native;
mod options;
mod overviews;
mod pixel_info;
mod polygonize;
mod rasterize;
mod reclassify;
mod sieve;
mod translate;
mod value;
mod vrt;
mod warp;

pub use calculate::{Calculate, ExpressionDialect, NoDataPolicy};
pub use contour::Contour;
pub use convert::{
    GdalOperationProgress, translate_to_path_with_progress, warp_to_path_with_progress,
};
pub use dem::{Dem, DemAlgorithm, DemMode};
pub use fill_nodata::FillNodata;
pub use info::{
    BandInfo, BandStatistics, Histogram, HistogramOptions, Info, MaskFlags, RasterInfo,
    StatisticsMode, StatisticsOrigin,
};
pub use native::{NativeBuildVrt, NativeDem, NativeRasterize, NativeTranslate, NativeWarp};
pub use options::{Connectivity, Mask, Resampling};
pub use overviews::{BuildOverviews, ClearOverviews, OverviewStorage, RefreshOverviews};
pub use pixel_info::{BandSample, PixelInfo, PixelSample, SampleLocation};
pub use polygonize::Polygonize;
pub use rasterize::Rasterize;
pub use reclassify::{Reclassify, Unmatched};
pub use sieve::Sieve;
pub use translate::Translate;
pub use value::PixelValue;
pub use vrt::BuildVrt;
pub use warp::Warp;

#[cfg(test)]
mod test_support {
    use std::path::Path;

    use gdal::{
        Dataset, DriverManager,
        raster::{Buffer, GdalType},
        spatial_ref::SpatialRef,
    };

    pub(super) fn fixture<T: GdalType + Copy>(
        path: &Path,
        width: usize,
        height: usize,
        values: &[T],
    ) -> anyhow::Result<()> {
        let mut ds = DriverManager::get_driver_by_name("GTiff")?
            .create_with_band_type::<T, _>(path, width, height, 1)?;
        ds.set_spatial_ref(&SpatialRef::from_epsg(4326)?)?;
        ds.set_geo_transform(&[0., 1., 0., height as f64, 0., -1.])?;
        ds.rasterband(1)?.write(
            (0, 0),
            (width, height),
            &mut Buffer::new((width, height), values.to_vec()),
        )?;
        ds.close()?;
        Ok(())
    }

    pub(super) fn pixels(path: &Path) -> anyhow::Result<Vec<f64>> {
        let ds = Dataset::open(path)?;
        let data = ds.rasterband(1)?.read_band_as::<f64>()?.data().to_vec();
        ds.close()?;
        Ok(data)
    }
}
