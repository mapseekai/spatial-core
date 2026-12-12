//! Vector file conversion. See `postgis::vector` for database operations.
//!
//! Use [`crate::operation::ScanMode`] when naming a scan policy shared by
//! operations. It is also available at the vector API boundary.

mod check_coverage;
mod check_geometry;
mod clean_coverage;
mod coverage;
mod execute;
mod info;
mod native;
mod options;
mod overlay;
mod simplify_coverage;
mod source;
mod target;
mod translate;

/// Shared scan policy. Prefer [`crate::operation::ScanMode`] in new code.
pub use crate::operation::ScanMode;
pub use check_coverage::CheckCoverage;
pub use check_geometry::{
    CheckGeometry, CheckScope, GeometryCheck, GeometryIssue, GeometryIssueKind, GeometryPolicy,
};
pub use clean_coverage::CleanCoverage;
pub use coverage::{CoverageCheck, CoverageLimits, MergeStrategy};
pub use info::{
    FieldInfo, GeometryFieldInfo, Info, LayerInfo, OgrFieldSubtype, OgrFieldType, OgrGeometryType,
    VectorInfo,
};
pub use native::NativeTranslate;
pub use options::{Clip, Dimensions, ErrorPolicy, GeometryType, SqlDialect, WriteMode};
pub use overlay::{Overlay, OverlayOperation};
pub use simplify_coverage::SimplifyCoverage;
pub use source::LayerSource;
pub use translate::Translate;

#[cfg(test)]
mod analysis_test_support {
    use std::path::Path;

    use gdal::{
        Dataset, DriverManager,
        spatial_ref::SpatialRef,
        vector::{
            Feature, FieldDefn, Geometry, LayerAccess, LayerOptions, OGRFieldType,
            OGRwkbGeometryType,
        },
    };

    pub(super) fn polygons(path: &Path, wkts: &[&str]) -> anyhow::Result<()> {
        let mut ds = DriverManager::get_driver_by_name("GPKG")?.create_vector_only(path)?;
        let srs = SpatialRef::from_epsg(3857)?;
        let layer = ds.create_layer(LayerOptions {
            name: "parcels",
            srs: Some(&srs),
            ty: OGRwkbGeometryType::wkbPolygon,
            ..Default::default()
        })?;
        FieldDefn::new("id", OGRFieldType::OFTInteger)?.add_to_layer(&layer)?;
        for (i, wkt) in wkts.iter().enumerate() {
            let mut feature = Feature::new(layer.defn())?;
            feature.set_field_integer(0, i as i32 + 10)?;
            if !wkt.is_empty() {
                feature.set_geometry(Geometry::from_wkt(wkt)?)?;
            }
            feature.create(&layer)?;
        }
        ds.close()?;
        Ok(())
    }

    pub(super) fn area(path: &Path) -> anyhow::Result<f64> {
        let ds = Dataset::open(path)?;
        let mut layer = ds.layer(0)?;
        let area = layer
            .features()
            .filter_map(|f| f.geometry().map(Geometry::area))
            .sum();
        ds.close()?;
        Ok(area)
    }
}
