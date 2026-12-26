#!/usr/bin/env bash
# cargo sort over the workspace root and each crate but generated workspace manifests, one argument per
# directory so paths with spaces survive. Extra arguments (such as --check) pass through.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"
cd "$(dirname "$0")/../.."
metadata=$(cargo metadata --locked --no-deps --format-version 1)
# Windows reports manifest paths with backslashes, and its jq ends lines with CRLF.
paths=$(jq --binary -r '.packages[] | select(.name != "workspace-hack" and .name != "workspace-features") | .manifest_path | sub("[/\\\\]Cargo\\.toml$"; "")' <<<"$metadata")
mapfile -t dirs <<<"$paths"
exec cargo sort "$@" --no-format . "${dirs[@]}"
