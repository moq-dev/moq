#!/usr/bin/env bash
# Every artifact linking kodecs-opus ships LICENSE-OPUS, a copy of the resolved kodecs-opus's
# notice: pyproject.toml's license-files only takes a path in this tree.
set -euo pipefail
cd "$(dirname "$0")/.."
metadata=$(cargo metadata --locked --format-version 1)
# Windows reports manifest paths with backslashes, and its jq ends lines with CRLF.
mapfile -t dirs < <(jq -r '.packages[] | select(.name == "kodecs-opus") | .manifest_path | gsub("\\\\"; "/") | rtrimstr("/Cargo.toml")' <<<"$metadata" | tr -d '\r')
if [[ ${#dirs[@]} -ne 1 ]]; then
    echo "error: LICENSE-OPUS needs exactly one resolved kodecs-opus, found ${#dirs[@]}" >&2
    exit 1
fi
if ! cmp LICENSE-OPUS "${dirs[0]}/LICENSE"; then
    echo "error: LICENSE-OPUS differs from ${dirs[0]}/LICENSE; copy it over" >&2
    exit 1
fi
