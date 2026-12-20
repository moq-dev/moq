#!/usr/bin/env bash
# Every artifact linking these crates ships a root copy of their notices, since
# pyproject.toml's license-files only takes a path in this tree. Each copy must match the
# resolved crate's file.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/jq.sh"
cd "$(dirname "$0")/.."
metadata=$(cargo metadata --locked --format-version 1)
status=0
# "<crate>:<file in the crate>:<copy at the root>"
for notice in kodecs-opus:LICENSE:LICENSE-OPUS jpeg-encoder:LICENSE-IJG:LICENSE-IJG; do
    IFS=: read -r crate file copy <<<"$notice"
    # Windows reports manifest paths with backslashes, and its jq ends lines with CRLF.
    mapfile -t dirs < <(jq --binary -r --arg crate "$crate" '.packages[] | select(.name == $crate) | .manifest_path | gsub("\\\\"; "/") | rtrimstr("/Cargo.toml")' <<<"$metadata")
    if [[ ${#dirs[@]} -ne 1 ]]; then
        echo "error: $copy needs exactly one resolved $crate, found ${#dirs[@]}" >&2
        status=1
    elif ! cmp "$copy" "${dirs[0]}/$file"; then
        echo "error: $copy differs from ${dirs[0]}/$file; copy it over" >&2
        status=1
    fi
done
exit "$status"
