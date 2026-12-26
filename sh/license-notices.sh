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

# LICENSE-OPENH264 combines the wrapper notice with Cisco's upstream/LICENSE and ARM's
# AArch64 assembly header from openh264-sys2; both upstream blocks must appear verbatim.
mapfile -t openh264_dirs < <(jq --binary -r '.packages[] | select(.name == "openh264-sys2") | .manifest_path | gsub("\\\\"; "/") | rtrimstr("/Cargo.toml")' <<<"$metadata")
if [[ ${#openh264_dirs[@]} -ne 1 ]]; then
    echo "error: LICENSE-OPENH264 needs exactly one resolved openh264-sys2, found ${#openh264_dirs[@]}" >&2
    status=1
else
    cisco="${openh264_dirs[0]}/upstream/LICENSE"
    arm="${openh264_dirs[0]}/upstream/codec/common/arm64/arm_aarch64_common.h"
    if [[ ! -f "$cisco" ]] || ! awk '
        NR == FNR { sub(/\r$/, ""); n = n $0 "\n"; next }
        { sub(/\r$/, ""); h = h $0 "\n" }
        END { exit !(length(n) > 0 && index(h, n) > 0) }
    ' "$cisco" LICENSE-OPENH264; then
        echo "error: LICENSE-OPENH264 is missing verbatim text from $cisco" >&2
        status=1
    fi
    if [[ ! -f "$arm" ]] || ! awk '
        NR == FNR {
            sub(/\r$/, "")
            if (!matched && /Copyright \(c\)  2024, ARM Ltd\./) on = 1
            if (on) {
                sub(/^ \* ? ? ? ? ?/, "")
                n = n $0 "\n"
                if (/POSSIBILITY OF SUCH DAMAGE\./) { matched = 1; on = 0 }
            }
            next
        }
        { sub(/\r$/, ""); h = h $0 "\n" }
        END { exit !(matched && length(n) > 0 && index(h, n) > 0) }
    ' "$arm" LICENSE-OPENH264; then
        echo "error: LICENSE-OPENH264 is missing verbatim ARM notice from $arm" >&2
        status=1
    fi
fi
exit "$status"
