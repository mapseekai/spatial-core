use super::{PostGisError, Result};
use gdal::spatial_ref::{AxisMappingStrategy, SpatialRef};

pub(super) const SRID_RANGE: std::ops::RangeInclusive<i32> = 1..=998_999;

/// Resolve the writer's EPSG target and normalize both CRSs to GIS axis order.
pub(super) fn resolve_target(
    source: &mut SpatialRef,
    explicit_srid: Option<i32>,
) -> Result<(i32, SpatialRef)> {
    let authority = source.auth_name();
    if authority.is_none()
        && matches!(
            source.name().as_deref(),
            Some("Undefined geographic SRS" | "Undefined Cartesian SRS")
        )
    {
        return Err(PostGisError::invalid_input(
            "source has no usable CRS".into(),
        ));
    }
    let srid = explicit_srid
        .or_else(|| match authority.as_deref() {
            Some("EPSG") => source.auth_code().ok(),
            _ => None,
        })
        .ok_or_else(|| {
            PostGisError::invalid_input(
                "source CRS has no EPSG identifier; specify a target SRID".into(),
            )
        })?;
    if !SRID_RANGE.contains(&srid) {
        return Err(PostGisError::invalid_input("invalid target SRID".into()));
    }
    let mut target =
        SpatialRef::from_epsg(srid as u32).map_err(|e| PostGisError::from_source(0, e))?;
    source.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    target.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    if explicit_srid.is_none() && *source != target {
        return Err(PostGisError::invalid_input(
            "source CRS differs from its EPSG authority; specify an explicit target".into(),
        ));
    }
    Ok((srid, target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdal::spatial_ref::CoordTransform;

    #[test]
    fn implicit_and_explicit_targets_use_gis_axis_order() -> anyhow::Result<()> {
        let mut source = SpatialRef::from_epsg(4326)?;
        let (srid, preserved) = resolve_target(&mut source, None)?;
        assert_eq!(srid, 4326);
        assert_eq!(
            preserved.axis_mapping_strategy(),
            AxisMappingStrategy::TraditionalGisOrder
        );
        let (srid, projected) = resolve_target(&mut source, Some(3857))?;
        assert_eq!(srid, 3857);
        let (mut x, mut y) = ([120.0], [30.0]);
        CoordTransform::new(&source, &projected)?.transform_coords(&mut x, &mut y, &mut [])?;
        assert!((x[0] - 13_358_338.90).abs() < 0.01);
        assert!((y[0] - 3_503_549.84).abs() < 0.01);
        Ok(())
    }

    #[test]
    fn explicit_target_allows_custom_or_inconsistent_crs_but_not_undefined() -> anyhow::Result<()> {
        for name in ["Undefined geographic SRS", "Undefined Cartesian SRS"] {
            let mut source =
                SpatialRef::from_wkt(&format!(r#"LOCAL_CS["{name}",UNIT["metre",1]]"#))?;
            assert!(
                resolve_target(&mut source, Some(3857))
                    .unwrap_err()
                    .is_invalid_input()
            );
        }
        for authority in ["", r#",AUTHORITY["EPSG","3857"]"#] {
            let mut source = SpatialRef::from_wkt(&format!(
                r#"GEOGCS["Custom",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]{authority}]"#
            ))?;
            assert_eq!(source.auth_name().is_some(), !authority.is_empty());
            assert!(
                resolve_target(&mut source, None)
                    .unwrap_err()
                    .is_invalid_input()
            );
            assert_eq!(resolve_target(&mut source, Some(3857))?.0, 3857);
        }
        Ok(())
    }

    #[test]
    fn srid_bounds_are_checked_before_epsg_lookup() -> anyhow::Result<()> {
        let mut source = SpatialRef::from_epsg(4326)?;
        for srid in [0, 999000] {
            assert!(
                resolve_target(&mut source, Some(srid))
                    .unwrap_err()
                    .is_invalid_input()
            );
        }
        for srid in [1, 998999] {
            // A valid PostGIS SRID need not exist in the installed EPSG database.
            if let Err(error) = resolve_target(&mut source, Some(srid)) {
                assert!(error.is_source());
                assert_eq!(error.record(), Some(0));
            }
        }
        Ok(())
    }
}
