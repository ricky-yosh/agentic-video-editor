#!/bin/bash

set -euo pipefail
if [[ $# -ne 1 || "$1" != *.tar.gz ]]; then
    printf 'Usage: %s OUTPUT.tar.gz\n' "$0" >&2
    exit 2
fi
if [[ "$(uname -s)" != Linux ]]; then
    printf 'Build the AVE Linux archive on Linux.\n' >&2
    exit 1
fi

repo="$(cd -- "$(dirname -- "$0")/../.." && pwd -P)"
output_dir="$(cd -- "$(dirname -- "$1")" && pwd -P)"
output="$output_dir/$(basename -- "$1")"
if [[ -e "$output" || -L "$output" ]]; then
    printf 'The output archive path must be new.\n' >&2
    exit 1
fi

build_dir="${CARGO_TARGET_DIR:-$repo/target/linux-build}"
mkdir -p -- "$build_dir"
build_dir="$(cd -- "$build_dir" && pwd -P)"
cargo build --locked --manifest-path "$repo/Cargo.toml" --target-dir "$build_dir"
cargo build --locked --manifest-path "$repo/frontend/Cargo.toml" --target-dir "$build_dir"

stage="$(mktemp -d "$output_dir/.ave-package.XXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
mkdir -- "$stage/AVE"
install -m 755 "$repo/packaging/launch-ave" "$stage/AVE/launch-ave"
install -m 755 "$build_dir/debug/ave" "$stage/AVE/ave-backend"
install -m 755 "$build_dir/debug/ave-frontend" "$stage/AVE/ave-frontend"
install -m 644 "$repo/LICENSE" "$stage/AVE/LICENSE"
tar -czf "$stage/AVE.tar.gz" -C "$stage" AVE
# Publish the finished archive without replacing a file created during the build.
ln -T -- "$stage/AVE.tar.gz" "$output"
printf '%s\n' "$output"
