#!/usr/bin/env bash
# Write the FFI interfaces of the last release and of this checkout as headers,
# so sh/api-diff/run.sh can diff them. usage: sh/api-diff/ffi.sh <out>
#
# - moq.h: the C header, from the newest `libmoq-v*` release archive, and from
#   libmoq's build script here.
# - moq-ffi.hpp: the UniFFI surface every binding is generated from, rendered as
#   the C++ header uniffi-bindgen-cpp writes for it, which declares each exported
#   item with its full signature. The baseline comes from the Linux library in
#   the newest `moq-ffi-v*` release's C++ native archive, which carries the
#   UniFFI metadata.
#
# The preprocessor strips comments from both, so a doc edit is not a change.
# <out>/surfaces.tsv lists each surface, its baseline version, and its file.
set -euo pipefail

out=${1:?usage: sh/api-diff/ffi.sh <out>}
cd "$(git rev-parse --show-toplevel)"
mkdir -p "$out/baseline" "$out/current"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Retry a GitHub request through a transient failure, then fail with it.
retry() {
    local attempt
    for attempt in 1 2; do
        "$@" && return
        echo "api-diff: retrying after a failed request ($attempt)" >&2
        sleep $((attempt * 5))
    done
    "$@"
}

c_asset='*-x86_64-unknown-linux-gnu.tar.gz'
ffi_asset='moq-ffi-default-*-x86_64-unknown-linux-gnu.tar.gz'

# First published (non-draft, non-prerelease) release in $3 whose tag matches
# regex $1 and whose uploaded assets include one matching glob $2. Warns on
# stderr for newer matching releases missing that asset, and prints the chosen
# tag on stdout (empty if this page had none).
pick_release() {
    local tag_re=$1 asset_glob=$2 releases=$3 rows kind tag
    rows=$(
        jq -r --arg tag_re "$tag_re" --arg asset_glob "$asset_glob" '
            def glob_regex:
                "^" + (gsub("(?<c>[.+^${}()|\\[\\]\\\\])"; "\\\(.c)") | gsub("\\*"; ".*") | gsub("\\?"; ".")) + "$";
            ($asset_glob | glob_regex) as $asset_re |
            [
                .[]
                | select((.draft | not) and (.prerelease | not) and ((.tag_name // "") | test($tag_re)))
                | {
                    tag: .tag_name,
                    ok: any(.assets[]?; ((.state // "uploaded") == "uploaded") and (.name | test($asset_re)))
                }
            ] as $matches |
            ($matches | map(select(.ok)) | first // null) as $found |
            ($matches | if $found then .[0:index($found)] else . end) as $skipped |
            ($skipped[] | "skip\t\(.tag)"),
            (if $found then "pick\t\($found.tag)" else empty end)
        ' <<<"$releases"
    )
    while IFS=$'\t' read -r kind tag; do
        case "$kind" in
            skip) echo "api-diff: skipping incomplete release $tag (missing $asset_glob)" >&2 ;;
            pick) printf '%s\n' "$tag" ;;
        esac
    done <<<"$rows"
}

# Copy release `tag`'s one asset matching `pattern` to `dest`. A release's assets never
# change, so a persistent runner downloads each once, keeping it under `dest`'s name.
# Releases unused for 30 days go.
cache=${XDG_CACHE_HOME:-$HOME/.cache}/moq-api-diff/ffi
mkdir -p "$cache"
find "$cache" -mindepth 1 -maxdepth 1 -mtime +30 -exec rm -rf {} +
asset() {
    local tag=$1 pattern=$2 dest=$3 kept staged
    kept=$cache/$tag/${dest##*/}
    if [[ ! -f "$kept" ]]; then
        mkdir -p "$cache/$tag"
        staged=$(mktemp -d "$cache/$tag/.staged.XXXXXX")
        retry gh release download "$tag" --repo moq-dev/moq --pattern "$pattern" --dir "$staged" --clobber
        # Fails unless the pattern matched exactly one asset.
        mv "$staged"/* "$kept"
        rm -rf "$staged"
    fi
    cp "$kept" "$dest"
    # `-c`: a concurrent run's prune may have just removed it, and a plain file in its
    # place would fail every later run's `mkdir -p`.
    touch -c "$cache/$tag"
}

# Strip comments without expanding includes or macros. Only GCC can: Clang has
# no -fpreprocessed, and is what `cc` and even `gcc` name on macOS.
gcc --version 2>/dev/null | grep -q 'Free Software Foundation' || {
    echo "api-diff: the FFI diff needs GCC to strip header comments; run \`just api-diff rust js\` without it" >&2
    exit 1
}
strip() {
    gcc -x "$1" -fpreprocessed -dD -E -P -w "$2" -o "$3"
}

# Find the newest published libmoq and moq-ffi releases carrying their Linux
# archives. Fetching 100 releases per page from the REST API covers both in one
# request on normal runs and skips partial releases whose Linux job never uploaded.
c_tag=
ffi_tag=
page=1
while [[ -z "$c_tag" || -z "$ffi_tag" ]]; do
    releases=$(retry gh api "repos/moq-dev/moq/releases?per_page=100&page=$page")
    count=$(jq 'if type == "array" then length else error("expected releases array") end' <<<"$releases")
    if [[ -z "$c_tag" ]]; then
        c_tag=$(pick_release '^libmoq-v' "$c_asset" "$releases")
    fi
    if [[ -z "$ffi_tag" ]]; then
        ffi_tag=$(pick_release '^moq-ffi-v' "$ffi_asset" "$releases")
    fi
    if ((count < 100)); then
        break
    fi
    page=$((page + 1))
done
if [[ -z "$c_tag" ]]; then
    echo "api-diff: no published libmoq release found with asset matching $c_asset" >&2
    exit 1
fi
if [[ -z "$ffi_tag" ]]; then
    echo "api-diff: no published moq-ffi release found with asset matching $ffi_asset" >&2
    exit 1
fi

# The header is the same in every archive; take the Linux x86_64 one.
mkdir -p "$work/c"
asset "$c_tag" "$c_asset" "$work/c/libmoq.tar.gz"
tar -xzf "$work/c/libmoq.tar.gz" -C "$work/c" --wildcards '*/include/moq.h'
strip c "$work"/c/*/include/moq.h "$out/baseline/moq.h"

# libmoq's build script writes the header into its OUT_DIR, which `cargo check` runs.
c_out=$(cargo check --locked -p libmoq --message-format=json |
    jq -r 'select(.reason == "build-script-executed") | select(.package_id | test("/libmoq#")) | .out_dir' | tail -1)
if [[ -z "$c_out" || ! -f "$c_out/include/moq.h" ]]; then
    echo "cargo check -p libmoq wrote no moq.h" >&2
    exit 1
fi
strip c "$c_out/include/moq.h" "$out/current/moq.h"

# uniffi-bindgen-cpp reads the metadata from a library for any target, so the
# x86_64 release library works on any host.
mkdir -p "$work/ffi"
asset "$ffi_tag" "$ffi_asset" "$work/ffi/moq-ffi.tar.gz"
tar -xzf "$work/ffi/moq-ffi.tar.gz" -C "$work/ffi" lib/libmoq_ffi.so
lib=$(cargo build-ffi --lib --message-format=json |
    jq -r 'select(.reason == "compiler-artifact" and .target.name == "moq_ffi") | .filenames[] | select(test("\\.(so|dylib)$"))' | tail -1)
if [[ -z "$lib" ]]; then
    echo "cargo build -p moq-ffi produced no shared library" >&2
    exit 1
fi

for side in baseline current; do
    source=$work/ffi/lib/libmoq_ffi.so
    [[ "$side" == baseline ]] || source=$lib
    uniffi-bindgen-cpp --library "$source" --config cpp/moq/uniffi.toml --out-dir "$work/cpp-$side" >&2
    # Named after the UniFFI namespace; the other headers are generator plumbing.
    strip c++ "$work/cpp-$side/moq.hpp" "$out/$side/moq-ffi.hpp"
done

printf 'moq.h\t%s\tmoq.h\nmoq-ffi (UniFFI)\t%s\tmoq-ffi.hpp\n' "${c_tag##*-v}" "${ffi_tag##*-v}" >"$out/surfaces.tsv"
