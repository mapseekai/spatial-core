#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."

# SpatiaLite can clean up global XML state while another thread validates a VRT.
# Only this SQL test needs ST_Buffer. Keep it in its own process (docs/POSTGIS.md §6).
spatial_sql=vector::translate::tests::sql_spatial_processing_and_destination_clip_are_read_back
SPATIALITE_LOAD=NO cargo test --locked "$@" -- --skip "$spatial_sql"

# An exact filter that matches no tests still exits successfully.
status=0
sql_result=$(SPATIALITE_LOAD=YES cargo test --locked "$@" --lib -- --exact "$spatial_sql" --format pretty --color never) || status=$?
printf '%s\n' "$sql_result"
if (( status != 0 )); then
    exit "$status"
fi
if [[ $(grep -Fxc "test $spatial_sql ... ok" <<<"$sql_result") != 1 ]]; then
    printf 'Expected exactly one passing test named %s\n' "$spatial_sql" >&2
    exit 1
fi
