#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 scripts/ci/check-structure.py
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
bash scripts/ci/test-gdal.sh
RUSTDOCFLAGS="${RUSTDOCFLAGS:-} -D warnings" cargo doc --locked --no-deps
cargo run --locked --example raster_convert
cargo run --locked --example vector_convert
cargo run --locked --example raster_process
cargo run --locked --example vector_process
cargo run --locked --example inspect
cargo run --locked --example raster_analysis
cargo run --locked --example vector_analysis

check_non_utf8_path() {
    local output status=0
    output=$(cargo run --locked --quiet --example "$@" 2>&1) || status=$?
    if [[ $status -ne 1 || $output != *'Open during OpenSource:'* ]]; then
        printf '%s\n' "Expected $1 to report a source open error (exit 1), got exit $status" "$output" >&2
        return 1
    fi
}

probe_dir=$(mktemp -d)
trap 'rmdir "$probe_dir"' EXIT
check_non_utf8_path inspect -- raster "$probe_dir/"$'missing-\xff.tif'
check_non_utf8_path vector_analysis -- "$probe_dir/"$'missing-\xff.geojson'
printf '%s\n' 'Non-UTF-8 paths reach source open in both examples'

git diff --check
