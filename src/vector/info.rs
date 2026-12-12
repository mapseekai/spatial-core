use crate::operation::ScanMode;
use crate::{
    config::gdal::GdalOptions,
    dataset::{Kind, Source},
    gdal_ext::{
        ffi::checked_gdal_call,
        query::{self, inspect_error},
    },
    operation::{Control, Error, Outcome, Result},
};
use gdal::{Metadata, vector::LayerAccess};
use std::collections::BTreeMap;

/// OGR storage type of an attribute column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OgrFieldType(u32);

impl OgrFieldType {
    /// Original OGR field type code, including unrecognized values.
    #[must_use]
    pub const fn raw_code(self) -> u32 {
        self.0
    }

    /// OGR display name, such as `Integer` or `DateTime`.
    #[must_use]
    pub fn name(self) -> String {
        if self.0 > gdal_sys::OGRFieldType::OFTMaxType {
            return "Unknown".into();
        }
        gdal::vector::field_type_to_name(self.0)
    }
}

/// OGR subtype qualifying an attribute's storage type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OgrFieldSubtype(u32);

impl OgrFieldSubtype {
    /// Original OGR field subtype code, including unrecognized values.
    #[must_use]
    pub const fn raw_code(self) -> u32 {
        self.0
    }

    /// OGR subtype name, `None` for no subtype or `Unknown` for a new code.
    #[must_use]
    pub const fn name(self) -> &'static str {
        use gdal_sys::OGRFieldSubType as subtype;
        match self.0 {
            subtype::OFSTNone => "None",
            subtype::OFSTBoolean => "Boolean",
            subtype::OFSTInt16 => "Int16",
            subtype::OFSTFloat32 => "Float32",
            subtype::OFSTJSON => "JSON",
            subtype::OFSTUUID => "UUID",
            _ => "Unknown",
        }
    }
}

/// A geometry column's declared OGR type, including its coordinate dimensions.
/// See [`super::GeometryType`] for geometry conversion options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OgrGeometryType(u32);

impl OgrGeometryType {
    /// Original OGR geometry code, preserving legacy 25D and ISO encodings.
    #[must_use]
    pub const fn raw_code(self) -> u32 {
        self.0
    }

    /// OGR display name including dimensions, or `Unknown` for a new code.
    #[must_use]
    pub fn name(self) -> String {
        if !self.is_known() {
            return "Unknown".into();
        }
        gdal::vector::geometry_type_to_name(self.0)
    }

    /// Whether the code declares a recognized Z (elevation) dimension.
    #[must_use]
    pub fn has_z(self) -> bool {
        self.is_known() && gdal::vector::geometry_type_has_z(self.0)
    }

    /// Whether the code declares a recognized M (measure) dimension.
    #[must_use]
    pub fn has_m(self) -> bool {
        self.is_known() && gdal::vector::geometry_type_has_m(self.0)
    }

    fn is_known(self) -> bool {
        use gdal_sys::OGRwkbGeometryType as wkb;
        // A generic GEOMETRY column (wkbUnknown) may itself declare Z or M.
        matches!(
            gdal::vector::geometry_type_flatten(self.0),
            wkb::wkbUnknown..=wkb::wkbTriangle | wkb::wkbNone | wkb::wkbLinearRing
        )
    }
}

/// An attribute column as declared by its driver.
#[derive(Debug)]
pub struct FieldInfo {
    /// Original column name.
    pub name: String,
    /// OGR field storage type.
    pub field_type: OgrFieldType,
    /// OGR subtype, such as Boolean, Int16, Float32 or JSON.
    pub field_subtype: OgrFieldSubtype,
    /// Formatting width; zero means unspecified.
    pub width: i32,
    /// Decimal precision.
    pub precision: i32,
    /// Whether null values are permitted.
    pub nullable: bool,
    /// Whether values are declared unique.
    pub unique: bool,
    /// Driver-provided default expression.
    pub default_value: Option<String>,
}
/// A geometry column, including its own spatial reference.
#[derive(Debug)]
pub struct GeometryFieldInfo {
    /// Original geometry-column name.
    pub name: String,
    /// OGR geometry type including Z/M flags.
    pub geometry_type: OgrGeometryType,
    /// Declared spatial reference WKT, when present.
    pub spatial_ref: Option<String>,
}
/// Inspection of one layer.
#[derive(Debug)]
pub struct LayerInfo {
    /// Source layer name.
    pub name: String,
    /// Attribute columns in source order.
    pub fields: Vec<FieldInfo>,
    /// All geometry columns, not only the first one.
    pub geometry_fields: Vec<GeometryFieldInfo>,
    /// Count, or None when the driver cannot answer without a forced scan.
    pub feature_count: Option<u64>,
    /// First geometry field extent as min-x/min-y/max-x/max-y.
    pub extent: Option<[f64; 4]>,
    /// Driver-declared support for fast feature counts.
    pub fast_feature_count: bool,
    /// Driver-declared support for fast extent queries.
    pub fast_extent: bool,
}
/// Owned vector metadata.
#[derive(Debug)]
pub struct VectorInfo {
    /// Canonical driver name.
    pub driver: String,
    /// Selected layers in order.
    pub layers: Vec<LayerInfo>,
    /// Explicitly selected metadata domains.
    pub metadata: BTreeMap<String, Vec<String>>,
}
/// Inspect vector schema, with inexpensive counts and extents by default.
#[derive(Debug, Clone)]
#[must_use]
pub struct Info {
    source: Source,
    layers: Option<Vec<String>>,
    count: ScanMode,
    extent: ScanMode,
    domains: Vec<String>,
    config: GdalOptions,
}
impl Info {
    /// Inspect all source layers; construction performs no I/O.
    pub fn new(source: impl Into<Source>) -> Self {
        Self {
            source: source.into(),
            layers: None,
            count: ScanMode::Fast,
            extent: ScanMode::Fast,
            domains: Vec::new(),
            config: GdalOptions::default(),
        }
    }
    /// Replace the set of inspected layer names.
    pub fn layers<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.layers = Some(names.into_iter().map(Into::into).collect());
        self
    }
    /// Permit a forced feature count; native drivers may block between cancellation checks.
    pub fn feature_count(mut self, mode: ScanMode) -> Self {
        self.count = mode;
        self
    }
    /// Permit a forced extent scan.
    pub fn extent(mut self, mode: ScanMode) -> Self {
        self.extent = mode;
        self
    }
    /// Select a raw metadata domain.
    pub fn metadata_domain(mut self, domain: impl Into<String>) -> Self {
        self.domains.push(domain.into());
        self
    }
    /// Apply configuration until input close.
    pub fn gdal_options(mut self, config: GdalOptions) -> Self {
        self.config = config;
        self
    }
    /// Execute synchronously.
    ///
    /// # Errors
    /// See [`Self::run_with`] for validation and execution errors.
    pub fn run(self) -> Result<Outcome<VectorInfo>> {
        self.run_with(&mut Control::default())
    }
    /// Execute with borrowed control.
    ///
    /// # Errors
    /// Returns an error for an invalid layer, projection or metadata request,
    /// cancellation, or a GDAL opening, inspection or close failure.
    pub fn run_with(self, control: &mut Control<'_>) -> Result<Outcome<VectorInfo>> {
        if self.domains.iter().any(|d| d.contains('\0')) {
            return Err(Error::invalid("metadata domain contains NUL"));
        }
        if let Some(names) = &self.layers {
            for name in names {
                crate::dataset::validate_text(name, "layer name")?;
            }
        }
        query::run(
            self.source,
            Kind::Vector,
            self.config,
            control,
            |input, progress| {
                let indices = self
                    .layers
                    .unwrap_or_else(|| input.layers().map(|layer| layer.name()).collect());
                let mut layers = Vec::with_capacity(indices.len());
                for (position, name) in indices.iter().enumerate() {
                    query::pulse(
                        progress,
                        position as f64 / indices.len().max(1) as f64,
                        c"inspecting vector layer",
                    )?;
                    let layer = input.layer_by_name(name).map_err(inspect_error)?;
                    let defn = layer.defn();
                    let fields = defn
                        .fields()
                        .enumerate()
                        .map(|(index, field)| {
                            let field_subtype = super::execute::field_subtype(defn, index)?;
                            Ok(FieldInfo {
                                name: field.name(),
                                field_type: OgrFieldType(field.field_type()),
                                field_subtype: OgrFieldSubtype(field_subtype),
                                width: field.width(),
                                precision: field.precision(),
                                nullable: field.is_nullable(),
                                unique: field.is_unique(),
                                default_value: field.default_value(),
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let geometry_fields = defn
                        .geom_fields()
                        .map(|field| {
                            Ok(GeometryFieldInfo {
                                name: field.name(),
                                geometry_type: OgrGeometryType(field.field_type()),
                                spatial_ref: field
                                    .spatial_ref()
                                    .ok()
                                    .map(|s| s.to_wkt())
                                    .transpose()
                                    .map_err(inspect_error)?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let feature_count = checked_gdal_call(|| match self.count {
                        ScanMode::Fast => layer.try_feature_count(),
                        ScanMode::Exact => Some(layer.feature_count()),
                    })
                    .map_err(inspect_error)?;
                    let extent = if geometry_fields.is_empty() {
                        None
                    } else {
                        match self.extent {
                            ScanMode::Fast => checked_gdal_call(|| layer.try_get_extent())
                                .map_err(inspect_error)?
                                .map_err(inspect_error)?,
                            ScanMode::Exact if feature_count == Some(0) => None,
                            ScanMode::Exact => Some(
                                checked_gdal_call(|| layer.get_extent())
                                    .map_err(inspect_error)?
                                    .map_err(inspect_error)?,
                            ),
                        }
                        .map(|b| [b.MinX, b.MinY, b.MaxX, b.MaxY])
                    };
                    // SAFETY: this layer remains borrowed from the live input; capability strings are static.
                    let (fast_feature_count, fast_extent) = unsafe {
                        (
                            gdal_sys::OGR_L_TestCapability(
                                layer.c_layer(),
                                c"FastFeatureCount".as_ptr(),
                            ) != 0,
                            gdal_sys::OGR_L_TestCapability(
                                layer.c_layer(),
                                c"FastGetExtent".as_ptr(),
                            ) != 0,
                        )
                    };
                    layers.push(LayerInfo {
                        name: layer.name(),
                        fields,
                        geometry_fields,
                        feature_count,
                        extent,
                        fast_feature_count,
                        fast_extent,
                    });
                }
                let metadata = self
                    .domains
                    .into_iter()
                    .map(|domain| {
                        let values = input.metadata_domain(&domain).unwrap_or_default();
                        (domain, values)
                    })
                    .collect();
                query::pulse(progress, 1.0, c"vector inspection complete")?;
                Ok(VectorInfo {
                    driver: input.driver().short_name(),
                    layers,
                    metadata,
                })
            },
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_metadata_codes_keep_all_bits_without_assuming_dimensions() {
        let field = OgrFieldType(u32::MAX);
        let subtype = OgrFieldSubtype(u32::MAX);
        let geometry = OgrGeometryType(u32::MAX);
        assert_eq!(field.raw_code(), u32::MAX);
        assert_eq!(subtype.raw_code(), u32::MAX);
        assert_eq!(geometry.raw_code(), u32::MAX);
        assert_eq!(field.name(), "Unknown");
        assert_eq!(subtype.name(), "Unknown");
        assert_eq!(geometry.name(), "Unknown");
        assert!(!geometry.has_z());
        assert!(!geometry.has_m());
    }

    #[test]
    fn geometry_dimensions_preserve_legacy_and_iso_codes() {
        use gdal_sys::OGRwkbGeometryType as wkb;
        for (code, z, m) in [
            (1000, true, false),
            (wkb::wkbPoint, false, false),
            (wkb::wkbPoint25D, true, false),
            (1001, true, false),
            (wkb::wkbPointM, false, true),
            (wkb::wkbPointZM, true, true),
        ] {
            let geometry = OgrGeometryType(code);
            assert_eq!(geometry.raw_code(), code);
            assert_eq!((geometry.has_z(), geometry.has_m()), (z, m), "{code}");
        }
    }

    #[test]
    fn generic_geometry_on_empty_layers_retains_its_dimensions() -> anyhow::Result<()> {
        use gdal::vector::{LayerOptions, OGRwkbGeometryType, geometry_type_set_modifier};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("generic.gpkg");
        let mut dataset =
            gdal::DriverManager::get_driver_by_name("GPKG")?.create_vector_only(&path)?;
        let cases = [
            ("geometry_z", true, false),
            ("geometry_m", false, true),
            ("geometry_zm", true, true),
        ];
        for (name, z, m) in cases {
            dataset.create_layer(LayerOptions {
                name,
                ty: geometry_type_set_modifier(OGRwkbGeometryType::wkbUnknown, z, m),
                ..Default::default()
            })?;
        }
        dataset.close()?;
        let info = Info::new(&path).run()?;
        for (name, z, m) in cases {
            let layer = info.value().layers.iter().find(|l| l.name == name).unwrap();
            let ty = layer.geometry_fields[0].geometry_type;
            assert_eq!((ty.has_z(), ty.has_m()), (z, m), "{name}");
            assert_eq!(
                ty.raw_code(),
                geometry_type_set_modifier(OGRwkbGeometryType::wkbUnknown, z, m)
            );
            assert_ne!(ty.name(), "Unknown");
        }
        Ok(())
    }

    #[test]
    fn inspection_preserves_declared_point_zm_on_an_empty_layer() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("measured.gpkg");
        let mut dataset =
            gdal::DriverManager::get_driver_by_name("GPKG")?.create_vector_only(&path)?;
        dataset.create_layer(gdal::vector::LayerOptions {
            name: "measured",
            ty: gdal_sys::OGRwkbGeometryType::wkbPointZM,
            ..Default::default()
        })?;
        dataset.close()?;

        let info = Info::new(&path).run()?;
        let geometry = info.value().layers[0].geometry_fields[0].geometry_type;
        assert_eq!(
            geometry.raw_code(),
            gdal_sys::OGRwkbGeometryType::wkbPointZM
        );
        assert_eq!(geometry.name(), "3D Measured Point");
        assert!(geometry.has_z() && geometry.has_m());
        Ok(())
    }

    #[test]
    fn schema_counts_and_extent_are_owned_and_cancellation_is_observed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("points.geojson");
        std::fs::write(
            &path,
            r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"first","enabled":true},"geometry":{"type":"Point","coordinates":[2,3]}},{"type":"Feature","properties":{"name":null,"enabled":false},"geometry":{"type":"Point","coordinates":[4,5]}}]}"#,
        )?;
        let result = Info::new(&path)
            .feature_count(ScanMode::Exact)
            .extent(ScanMode::Exact)
            .run()?;
        assert_eq!(result.value().layers[0].feature_count, Some(2));
        assert_eq!(result.value().layers[0].extent, Some([2., 3., 4., 5.]));
        let fields = &result.value().layers[0].fields;
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].field_subtype.name(), "None");
        let enabled = &fields[1];
        assert_eq!(enabled.name, "enabled");
        assert_eq!(enabled.field_type.name(), "Integer");
        assert_eq!(
            enabled.field_type.raw_code(),
            gdal_sys::OGRFieldType::OFTInteger
        );
        assert_eq!(enabled.field_subtype.name(), "Boolean");
        assert_eq!(
            enabled.field_subtype.raw_code(),
            gdal_sys::OGRFieldSubType::OFSTBoolean
        );
        let cancellation = crate::control::Cancellation::default();
        cancellation.cancel();
        let error = Info::new(&path)
            .run_with(&mut Control::default().cancellation(&cancellation))
            .unwrap_err();
        assert_eq!(error.kind(), crate::operation::ErrorKind::Cancelled);
        Ok(())
    }
}
