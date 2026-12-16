#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
: "${SPATIAL_CORE_DUCKDB_EXTENSION_DIR:?Provision the signed patched Spatial repository and official httpfs first}"
: "${SPATIAL_CORE_DUCKDB_SPATIAL_PUBLIC_KEY:?Set the trusted Spatial RSA public key file}"
test -f "$SPATIAL_CORE_DUCKDB_SPATIAL_PUBLIC_KEY"
test -f "$SPATIAL_CORE_DUCKDB_EXTENSION_DIR/httpfs.duckdb_extension"
python3 -c 'import ast,pathlib; ast.parse(pathlib.Path("scripts/native/sign-duckdb-spatial.py").read_text())'
bash -n scripts/native/build-duckdb-spatial.sh
python3 scripts/native/test-build-paths.py
python3 scripts/ci/check-structure.py
cargo clippy --locked --features duckdb --all-targets -- -D warnings
cargo run --locked --features duckdb --example duckdb_install
# Keep SpatiaLite's ST_Buffer in a separate process from parallel VRT readers (docs/POSTGIS.md §6).
spatial_sql=vector::translate::tests::sql_spatial_processing_and_destination_clip_are_read_back
SPATIALITE_LOAD=NO cargo test --locked --features duckdb -- --skip "$spatial_sql"
sql_result=$(SPATIALITE_LOAD=YES cargo test --locked --features duckdb --lib -- --exact "$spatial_sql" --format pretty)
printf '%s\n' "$sql_result"
grep -Fq "test $spatial_sql ... ok" <<<"$sql_result"
# Select only DuckDB ignored integration tests; never run PostGIS by accident.
cargo test --locked --features duckdb --lib duckdb:: -- --ignored --test-threads=1
RUSTDOCFLAGS="${RUSTDOCFLAGS:-} -D warnings" cargo doc --locked --features duckdb --no-deps
cargo run --locked --features duckdb --example duckdb_vector
