use super::{source::SourceInfo, writer::RasterWriteOptions};
use crate::postgis::{
    Result, TableName,
    connection::Capabilities,
    transaction::{CopyFormat, FinalSql, TableColumn, TablePlan},
};

pub(super) fn plan(
    info: &SourceInfo,
    options: &RasterWriteOptions,
    table: &TableName,
    caps: &Capabilities,
) -> Result<TablePlan> {
    let raster_type = caps.raster_function("raster")?;
    let raster = info.schema.raster.sql();
    let columns = vec![
        TableColumn {
            name: info.schema.identity.as_str().into(),
            sql_type: "bigint".into(),
            nullable: false,
            identity: true,
        },
        TableColumn {
            name: info.schema.raster.as_str().into(),
            sql_type: raster_type,
            nullable: false,
            identity: false,
        },
    ];
    let hull = format!("{}({raster})", caps.raster_function("st_convexhull")?);
    let index = format!("CREATE INDEX ON {} USING gist ({hull})", table.sql());
    // Select only constraints that hold for this grid; NEVER infer regular blocking from tiling alone.
    let mut constraints = vec![
        "srid",
        "scale_x",
        "scale_y",
        "same_alignment",
        "num_bands",
        "pixel_types",
        "nodata_values",
        "out_db",
        "extent",
    ];
    if info.fixed_tiles {
        constraints.extend(["blocksize_x", "blocksize_y"]);
    }
    let names = constraints
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(",");
    let add = caps.raster_function("addrasterconstraints")?;
    let constraints = FinalSql::Check {
        sql: format!(
            "SELECT {add}($1::text::name, $2::text::name, $3::text::name, VARIADIC ARRAY[{names}]::text[])"
        ),
        parameters: vec![
            table.schema().into(),
            table.table().into(),
            info.schema.raster.as_str().into(),
        ],
    };
    let pixel_types = format!(
        "{{{}}}",
        info.schema
            .bands
            .iter()
            .map(|b| b.pixel_type.name())
            .collect::<Vec<_>>()
            .join(",")
    );
    let nodata = format!(
        "{{{}}}",
        info.schema
            .bands
            .iter()
            .map(|b| b
                .nodata
                .map(|v| v.to_string())
                .unwrap_or_else(|| "NULL".into()))
            .collect::<Vec<_>>()
            .join(",")
    );
    let outdb = matches!(options.storage, super::RasterStorage::OutDb { .. });
    let outdb = format!(
        "{{{}}}",
        vec![outdb.to_string(); info.schema.bands.len()].join(",")
    );
    // raster_columns can deparse unrelated constraints while their tables are dropped.
    // Its helpers use LIKE and split_part on CHECK text, even inside quoted names.
    // Reject ambiguous names with the same patterns before committing a new table.
    let check = FinalSql::Check {
        sql: r"WITH checks AS MATERIALIZED (
                 SELECT pg_catalog.pg_get_expr(c.conbin, c.conrelid, true) AS expr
                 FROM pg_catalog.pg_constraint c
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND c.conkey = ARRAY[a.attnum]
                 WHERE c.conrelid = $1::text::regclass AND c.contype = 'c' AND a.attname = $2::text::name
             )
             SELECT COALESCE(
                 format('%I', $2) NOT LIKE ALL (ARRAY[
                     '% = %', '% @ %', '%st_srid(%', '%st_scalex(%', '%st_scaley(%',
                     '%st_width(%', '%st_height(%', '%st_numbands(%',
                     '%_raster_constraint_pixel_types(%', '%_raster_constraint_nodata_values(%',
                     '%_raster_constraint_out_db(%'
                 ])
                 AND bool_or(expr = format('st_srid(%I) = %s', $2, $3::text))
                 AND bool_or(expr = format('st_numbands(%I) = %s', $2, $4::text))
                 AND bool_or(expr = format('_raster_constraint_pixel_types(%I) = %L::text[]', $2, $5::text::text[]))
                 AND bool_or(expr = format('_raster_constraint_out_db(%I) = %L::boolean[]', $2, $6::text::boolean[]))
                 AND bool_or(starts_with(expr, format('_raster_constraint_nodata_values(%I) = ', $2))
                     AND cardinality(substring(expr FROM E'''([^'']*)''::numeric\\[\\]$')::numeric[]) = $4::text::integer)
                 AND bool_or(strpos(expr, format('st_scalex(%I)', $2)) > 0 AND expr LIKE '% = %')
                 AND bool_or(strpos(expr, format('st_scaley(%I)', $2)) > 0 AND expr LIKE '% = %')
                 AND bool_or(starts_with(expr, format('st_samealignment(%I, ', $2)))
                 AND bool_or(starts_with(expr, format('st_envelope(%I) @ ', $2)))
                 AND (NOT $7::text::boolean OR (
                     format('%I', $2) NOT LIKE ALL (ARRAY['%= %', '%ANY (ARRAY[%'])
                     AND bool_or(expr = format('st_width(%I) = %s', $2, $8::text))
                     AND bool_or(expr = format('st_height(%I) = %s', $2, $9::text))
                 )), false)
             FROM checks"
            .into(),
        parameters: vec![
            table.sql(),
            info.schema.raster.as_str().into(),
            info.schema.srid.to_string(),
            info.schema.bands.len().to_string(),
            pixel_types.clone(),
            outdb.clone(),
            info.fixed_tiles.to_string(),
            info.tile_size.0.to_string(),
            info.tile_size.1.to_string(),
        ],
    };
    // PostGIS rounds scale and NoData in its catalog. Check the full precision in stored headers.
    let values = FinalSql::Check {
        sql: format!(
            "SELECT NOT EXISTS(SELECT 1 FROM {} WHERE {}({raster}) IS DISTINCT FROM $1::text::float8 OR {}({raster}) IS DISTINCT FROM $2::text::float8 OR ARRAY(SELECT {}({raster},b) FROM generate_series(1,{}({raster})) b) IS DISTINCT FROM $3::text::float8[] OR {}({raster}) IS DISTINCT FROM $4::text::integer OR {}({raster}) IS DISTINCT FROM $5::text::float8 OR {}({raster}) IS DISTINCT FROM $6::text::float8 OR ARRAY(SELECT {}({raster},b) FROM generate_series(1,{}({raster})) b) IS DISTINCT FROM $7::text::text[] OR ARRAY(SELECT {}({raster},b) IS NOT NULL FROM generate_series(1,{}({raster})) b) IS DISTINCT FROM $8::text::boolean[])",
            table.sql(),
            caps.raster_function("st_scalex")?,
            caps.raster_function("st_scaley")?,
            caps.raster_function("st_bandnodatavalue")?,
            caps.raster_function("st_numbands")?,
            caps.raster_function("st_srid")?,
            caps.raster_function("st_skewx")?,
            caps.raster_function("st_skewy")?,
            caps.raster_function("st_bandpixeltype")?,
            caps.raster_function("st_numbands")?,
            caps.raster_function("st_bandpath")?,
            caps.raster_function("st_numbands")?,
        ),
        parameters: vec![
            info.schema.geo_transform[1].to_string(),
            info.schema.geo_transform[5].to_string(),
            nodata,
            info.schema.srid.to_string(),
            info.schema.geo_transform[2].to_string(),
            info.schema.geo_transform[4].to_string(),
            pixel_types,
            outdb,
        ],
    };
    let extent_sql = super::metadata::extent_sql(table, &info.schema.raster, caps)?;
    Ok(TablePlan {
        columns,
        copy_format: CopyFormat::Text,
        srid: info.schema.srid,
        allow_empty: false,
        total: Some(info.count),
        finalize: vec![FinalSql::Execute(index), constraints, check],
        verify: Some(values),
        extent_sql,
    })
}
