#!/bin/bash

set -euo pipefail
if [[ $# -lt 1 || $# -gt 2 || "${!#}" != *.app ]]; then
    printf 'Usage: %s [PROJECT.ave.json] OUTPUT.app\n' "$0" >&2
    exit 2
fi

script_dir="$(cd -- "$(dirname -- "$0")" && pwd -P)"
repo="$(cd -- "$script_dir/../.." && pwd -P)"
project=
if [[ $# -eq 2 ]]; then
    project="$(cd -- "$(dirname -- "$1")" && pwd -P)/$(basename -- "$1")"
    if [[ ! -f "$project" ]]; then
        printf 'The optional startup project must exist.\n' >&2
        exit 1
    fi
fi
output_dir="$(cd -- "$(dirname -- "${!#}")" && pwd -P)"
output="$output_dir/$(basename -- "${!#}")"
if [[ -e "$output" || -L "$output" ]]; then
    printf 'The output bundle path must be new.\n' >&2
    exit 1
fi

build_dir="${CARGO_TARGET_DIR:-$repo/target/macos-build}"
mkdir -p -- "$build_dir"
build_dir="$(cd -- "$build_dir" && pwd -P)"
cargo build --locked --manifest-path "$repo/Cargo.toml" --target-dir "$build_dir"
cargo build --locked --manifest-path "$repo/frontend/Cargo.toml" --target-dir "$build_dir"

stage="$(mktemp -d "$output_dir/.ave-package.XXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
bundle="$stage/AVE.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp "$script_dir/Info.plist" "$bundle/Contents/"
install -m 755 "$repo/packaging/launch-ave" "$bundle/Contents/MacOS/launch-ave"
install -m 755 "$build_dir/debug/ave" "$bundle/Contents/MacOS/ave-backend"
install -m 755 "$build_dir/debug/ave-frontend" "$bundle/Contents/MacOS/ave-frontend"
if [[ -n "$project" ]]; then
    printf '%s\n' "$project" > "$bundle/Contents/Resources/project-path"
fi
codesign --force --deep --sign - "$bundle"
codesign --verify --deep --strict "$bundle"
# Claim a fresh destination before copying the signed bundle into it.
mkdir -- "$output"
ditto "$bundle" "$output"
codesign --verify --deep --strict "$output"
printf '%s\n' "$output"
