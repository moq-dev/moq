#!/usr/bin/env bash
# Write the FFI interfaces of the last release and of this checkout as headers,
# so sh/api-diff/run.sh can diff them. usage: sh/api-diff/ffi.sh <out> [--since-minor MINOR]
#
# - moq.h: the C header, from an archive of the selected published `libmoq-v*`
#   release, and from libmoq's build script here.
# - moq-ffi.hpp: the UniFFI surface every binding is generated from, rendered as
#   the C++ header uniffi-bindgen-cpp writes for it, which declares each exported
#   item with its full signature. The baseline comes from a library artifact of
#   the selected published `moq-ffi-v*` release (preferring the Linux C++ archive,
#   or another published target's library / XCFramework from the same release).
#
# The preprocessor strips comments from both, so a doc edit is not a change.
# <out>/surfaces.tsv lists each surface, its baseline version, and its file.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"

out=${1:?usage: sh/api-diff/ffi.sh <out> [--since-minor MINOR]}
minor=
if (($# > 1)); then
    [[ $# == 3 && $2 == --since-minor && $3 =~ ^[0-9]+\.[0-9]+$ ]] || exit 2
    minor=$3
fi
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
    echo "api-diff: the FFI diff needs GNU GCC to strip header comments. Put GNU gcc first on PATH or run the check on Linux." >&2
    exit 1
}
strip() {
    gcc -x "$1" -fpreprocessed -dD -E -P -w "$2" -o "$3"
}

gh auth token --hostname github.com >/dev/null || {
    echo "api-diff: FFI release assets need GitHub access. Run gh auth login or set GH_TOKEN." >&2
    exit 1
}
selection=$(python3 sh/api-diff/ffi_baseline.py select ${minor:+"$minor"})
IFS=$'\t' read -r c_tag c_asset ffi_tag ffi_asset <<<"$selection"
if [[ -z "$c_tag" || -z "$c_asset" || -z "$ffi_tag" || -z "$ffi_asset" ]]; then
    echo "api-diff: failed to resolve libmoq and moq-ffi baseline releases" >&2
    exit 1
fi

# The header is the same in every platform archive of the selected release.
mkdir -p "$work/c"
asset "$c_tag" "$c_asset" "$work/c/$c_asset"
python3 sh/api-diff/ffi_baseline.py extract-c-header "$work/c/$c_asset" "$work/c/moq.h" >/dev/null
strip c "$work/c/moq.h" "$out/baseline/moq.h"

# libmoq's build script writes the header into its OUT_DIR, which `cargo check` runs.
c_out=$(cargo check --locked -p libmoq --message-format=json |
    jq --binary -r 'select(.reason == "build-script-executed") | select(.package_id | test("/libmoq#")) | .out_dir' | tail -1)
if [[ -z "$c_out" || ! -f "$c_out/include/moq.h" ]]; then
    echo "cargo check -p libmoq wrote no moq.h" >&2
    exit 1
fi
strip c "$c_out/include/moq.h" "$out/current/moq.h"

# uniffi-bindgen-cpp reads the metadata from a library for any target, so any
# compiled library artifact of the selected release works on any host.
mkdir -p "$work/ffi"
asset "$ffi_tag" "$ffi_asset" "$work/ffi/$ffi_asset"
baseline_lib=$(python3 sh/api-diff/ffi_baseline.py extract-ffi-lib "$work/ffi/$ffi_asset" "$work/ffi/extracted")
lib=$(bash sh/build-ffi.sh --lib --message-format=json |
    jq --binary -r 'select(.reason == "compiler-artifact" and .target.name == "moq_ffi") | .filenames[] | select(test("\\.(so|dylib)$"))' | tail -1)
if [[ -z "$lib" ]]; then
    echo "cargo build -p moq-ffi produced no shared library" >&2
    exit 1
fi

for side in baseline current; do
    source=$baseline_lib
    [[ "$side" == baseline ]] || source=$lib
    uniffi-bindgen-cpp --library "$source" --config cpp/moq/uniffi.toml --out-dir "$work/cpp-$side" >&2
    # Named after the UniFFI namespace; the other headers are generator plumbing.
    strip c++ "$work/cpp-$side/moq.hpp" "$out/$side/moq-ffi.hpp"
done

printf 'moq.h\t%s\tmoq.h\nmoq-ffi (UniFFI)\t%s\tmoq-ffi.hpp\n' "${c_tag##*-v}" "${ffi_tag##*-v}" >"$out/surfaces.tsv"
