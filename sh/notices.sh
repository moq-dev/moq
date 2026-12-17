#!/usr/bin/env bash
set -euo pipefail

# Generate the THIRD-PARTY-NOTICES a native artifact ships, with cargo-about.
#
# MIT, BSD, and ISC require a binary redistribution to carry each crate's copyright and
# license text, so every package step generates the notices of the crates its build links
# (about.toml picks the licenses, notices/about.hbs renders them), and fails when a crate
# under a license about.toml does not accept, or without license text, would ship.
#
#   generate --crate CRATE [--features LIST | --all-features] [--target TARGET]... --output FILE
#       the notices of a crate's build, for the targets it ships
#   collect --version VERSION --output FILE TARGET=DIR...
#       the union of the notices rs/moq-ffi/build.sh staged beside each target's prebuilt
#       moq-ffi library, for a package bundling several; a library of a release from before
#       they were staged gets them generated from its moq-ffi-v<VERSION> tag
#   check
#       every artifact with all features on every target, so a pull request learns of a
#       crate without license text, or a stale clarification, before a release does

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# The workspace crates published as native artifacts.
ARTIFACTS=(moq-ffi libmoq moq-gst moq-cli moq-relay moq-boy)

# TODO(migration): the moq-ffi releases whose libraries were staged without notices, which
# `collect` regenerates from the tag as `cargo build-ffi` built each: with openh264. Every
# later release stages them, so a missing file there fails.
UNSTAGED_RELEASES=" 0.22.0 0.22.1 0.22.2 0.22.3 0.22.4 "

SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT

fail() {
    echo "error: $*" >&2
    exit 1
}

# A path cargo-about reads from about.toml: Windows' native form under Git Bash.
native() {
    if command -v cygpath >/dev/null; then cygpath -m "$1"; else printf '%s' "$1"; fi
}

# render WORKSPACE CRATE OUTPUT [cargo-about args...]: the notices of CRATE in WORKSPACE.
render() {
    local workspace=$1 crate=$2 output=$3 dir
    shift 3
    dir="$(mktemp -d "$SCRATCH/render.XXXXXX")"
    # Clarifications name this repository's texts under /MOQ_ROOT/, as cargo-about reads a
    # relative path from the crate's own directory.
    sed "s|/MOQ_ROOT/|$(native "$ROOT")/|" "$ROOT/about.toml" >"$dir/about.toml"
    # --fail: a crate whose license cargo-about cannot determine fails, not just warns.
    if ! cargo-about generate --locked --fail --config "$dir/about.toml" \
        --manifest-path "$workspace/rs/$crate/Cargo.toml" "$@" \
        --output-file "$dir/notices" "$ROOT/notices/about.hbs" 2>"$dir/log"; then
        cat "$dir/log" >&2
        fail "cargo-about could not generate $crate's notices"
    fi
    # cargo-about only warns when a clarification's files no longer match, and falls back
    # to what it finds itself, which would drop the texts the clarification adds.
    if grep 'failed to validate all files specified in clarification' "$dir/log" >&2; then
        fail "a clarification in about.toml no longer matches its crate; check the new text and update it"
    fi
    if grep '^MISSING LICENSE TEXT: ' "$dir/notices" >&2; then
        fail "$crate links a crate without license text"
    fi
    mv "$dir/notices" "$output"
}

# The union of notices files: their sections, each once.
union() {
    awk 'BEGIN { RS = "\f" } !seen[$0]++ { printf "%s%s", (n++ ? "\f" : ""), $0 }' "$@"
}

generate() {
    local crate="" output="" args=()
    while [[ $# -gt 0 ]]; do
        case $1 in
            --crate) crate=$2 && shift 2 ;;
            --output) output=$2 && shift 2 ;;
            # An empty list builds the default features.
            --features) [[ -z "$2" ]] || args+=(--features "$2") && shift 2 ;;
            --target) args+=(--target "$2") && shift 2 ;;
            --all-features) args+=(--all-features) && shift ;;
            *) fail "unknown generate option: $1" ;;
        esac
    done
    [[ -n "$crate" && -n "$output" ]] || fail "generate needs --crate and --output"
    render "$ROOT" "$crate" "$output" ${args[@]+"${args[@]}"}
}

collect() {
    local version="" output="" source="" parts=() target dir
    while [[ $# -gt 0 && $1 == --* ]]; do
        case $1 in
            --version) version=$2 && shift 2 ;;
            --output) output=$2 && shift 2 ;;
            *) fail "unknown collect option: $1" ;;
        esac
    done
    [[ -n "$version" && -n "$output" && $# -gt 0 ]] || fail "collect needs --version, --output, and TARGET=DIR slices"
    for slice in "$@"; do
        target=${slice%%=*}
        dir=${slice#*=}
        if [[ -f "$dir/THIRD-PARTY-NOTICES" ]]; then
            [[ -s "$dir/THIRD-PARTY-NOTICES" ]] || fail "$dir/THIRD-PARTY-NOTICES is empty"
            parts+=("$dir/THIRD-PARTY-NOTICES")
        elif [[ "$UNSTAGED_RELEASES" == *" $version "* ]]; then
            if [[ -z "$source" ]]; then
                source="$SCRATCH/moq-ffi-v$version"
                local tag="refs/tags/moq-ffi-v$version"
                git -C "$ROOT" rev-parse --verify --quiet "$tag" >/dev/null ||
                    git -C "$ROOT" fetch --quiet --depth=1 --no-tags origin "$tag:$tag"
                mkdir -p "$source"
                git -C "$ROOT" archive "$tag" | tar -x -C "$source"
            fi
            render "$source" moq-ffi "$SCRATCH/$target" --features openh264 --target "$target"
            parts+=("$SCRATCH/$target")
        else
            fail "$dir/THIRD-PARTY-NOTICES is missing, and moq-ffi $version is no release staged without notices"
        fi
    done
    union "${parts[@]}" >"$output"
}

check() {
    for crate in "${ARTIFACTS[@]}"; do
        render "$ROOT" "$crate" "$SCRATCH/$crate" --all-features
    done
    # Every text kept here is one a clarification ships.
    while IFS= read -r file; do
        grep -qF "/MOQ_ROOT/$file\"" "$ROOT/about.toml" || fail "about.toml ships no clarification with $file"
    done < <(cd "$ROOT" && find notices/vendored notices/supplements -type f ! -name README.md | sort)
}

[[ $# -gt 0 ]] || fail "usage: $0 generate|collect|check [options]"
command=$1
shift
case $command in
    generate) generate "$@" ;;
    collect) collect "$@" ;;
    check) check "$@" ;;
    *) fail "unknown command: $command" ;;
esac
