#!/usr/bin/env bash
set -euo pipefail

py_dir="$(dirname "$0")/../../../py"
config_dir="$py_dir/moq-rs/docs"
output_dir="$1"

# Autosummary writes stubs into its source directory. Give each build its own
# source tree so a site build and the Python checks can run side by side.
mkdir -p "$output_dir"
source_dir=$(mktemp -d "$output_dir/.sphinx.XXXXXX")
trap 'rm -rf "$source_dir"' EXIT
cp "$config_dir/index.md" "$source_dir/"
uv run --project "$py_dir/.." --isolated --locked --only-group docs \
    sphinx-build -b html -W --keep-going -c "$config_dir" -d "$source_dir/.doctrees" \
    "$source_dir" "$output_dir"
