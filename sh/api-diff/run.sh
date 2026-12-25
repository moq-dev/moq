#!/usr/bin/env bash
# Diff every published package's public API against its last release: Rust
# crates through cargo-semver-checks against crates.io, `@moq/*` packages
# through their committed API reports against ones rendered from the source of
# `release` (or API_DIFF_BASE), and the FFI interfaces (`moq.h` and moq-ffi's UniFFI
# surface) as headers against the released archives. `floors` holds each package's
# minimum Python, Rust, or JS engine to that same base (sh/api-diff/floors.py), where
# a raised one is a break. Writes target/api-diff/report.md and prints it.
#
# usage: sh/api-diff/run.sh [--since-minor | [--deny] [--changed=BASE]] [rust|js|ffi|floors]...
#
# --since-minor includes additions since the last breaking cut, including new surfaces.
# --changed=BASE diffs only the surfaces the branch's diff since BASE can change
# (sh/api-diff/scope.py), as main's merge queue does while the cycle is additive.
#
# --deny exits 1 on any break, for backports into `release`. Without it the run
# only reports, as the cut PR does: release-plz bumps Rust versions after the cut
# lands, so a break there is expected. Feature PRs record migration in their
# Impact section; the breaking cut writes the MIGRATE.md version sections.
# For JS and FFI, sh/api-diff/breaks.awk tells a break from additions.
# JS reports sort each union's members, since TypeScript orders them by program
# and the committed reports and the baseline come from different programs. Object
# variants sort by their shared literal tag, so adding a field to one with a unique
# tag leaves it in place. Object variants with no shared tag or a shared tag value,
# and references (sorted by export location), can still move on a compatible change, which then reads as a break and fails --deny
# until rendered; that fails closed. See sortUnion in js/common/api.ts.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"

usage="usage: sh/api-diff/run.sh [--since-minor | [--deny] [--changed=BASE]] [rust|js|ffi|floors]..."
minor=
cut=
deny=
changed=
backends=()
for arg in "$@"; do
    case "$arg" in
        --since-minor) cut=1 ;;
        --deny) deny=1 ;;
        --changed=?*) changed=${arg#--changed=} ;;
        rust | js | ffi | floors) backends+=("$arg") ;;
        *)
            echo "$usage" >&2
            exit 2
            ;;
    esac
done
((${#backends[@]})) || backends=(rust js ffi floors)

cd "$(git rev-parse --show-toplevel)"
root=$PWD
out=$root/target/api-diff
if [[ -n "$cut" ]]; then
    if [[ -n "$deny$changed" ]]; then
        echo "$usage" >&2
        exit 2
    fi
    minor=$(jq --binary -er '.minor // error("api-diff: version.json has no minor")' version.json)
    cut=moq-net-v$minor.0
fi
base=${API_DIFF_BASE:-${cut:-origin/release}}
rm -rf "$out"
mkdir -p "$out"

# `<backend> [name]` lines; a backend with none is skipped.
declare -A scoped=()
if [[ -n "$changed" ]]; then
    selection=$(python3 sh/api-diff/scope.py "$changed")
    while read -r backend name; do
        [[ -n "$backend" ]] || continue
        scoped[$backend]=1
        [[ -z "$name" ]] || scoped["$backend $name"]=1
    done <<<"$selection"
    picked=()
    for backend in "${backends[@]}"; do
        [[ ! -v "scoped[$backend]" ]] || picked+=("$backend")
    done
    backends=("${picked[@]}")
fi

# Whether a scoped run covers this backend's surface `name`.
wanted() {
    [[ -z "$changed" || -v "scoped[$1 $2]" ]]
}

# The backends that read the baseline's source need its commit.
require_base() {
    git rev-parse --verify --quiet "$base^{commit}" >/dev/null || {
        echo "api-diff: $base does not exist; fetch it or set API_DIFF_BASE" >&2
        exit 1
    }
}

summary=$out/summary.md
details=$out/details.md
printf '| Surface | Baseline | Result |\n| --- | --- | --- |\n' >"$summary"
: >"$details"

# Record one surface's row, and its diff when it changed.
row() {
    local surface=$1 baseline=$2 result=$3 body=${4:-} lang=${5:-diff}
    printf '| %s | %s | %s |\n' "$surface" "$baseline" "$result" >>"$summary"
    [[ -n "$body" ]] || return 0
    printf '\n### %s\n\n%s%s\n%s\n%s\n' "$surface" '````' "$lang" "$body" '````' >>"$details"
}

# Diff a baseline file against its current one, as a break, additions, or unchanged,
# by `lang`'s rule in breaks.awk.
compare() {
    local lang=$1 surface=$2 baseline=$3 old=$4 new=$5 body full
    if [[ ! -f "$new" ]]; then
        row "$surface" "$baseline" break "(removed)"
        return
    fi
    if [[ ! -f "$old" ]]; then
        if [[ -n "$cut" && "$lang" == js ]]; then
            # Two regular files keep the diff header at four lines, even for a new entrypoint.
            old=$out/empty
            : >"$old"
            body=$(git diff --no-index --no-color "$old" "$new" | tail -n +5) || [[ $? == 1 ]]
        fi
        row "$surface" "$baseline" new "${body:-}"
        return
    fi
    # Exit 1 means the files differ; anything above that is an error.
    body=$(git diff --no-index --no-color --no-prefix -U3 "$old" "$new" | tail -n +5) || [[ $? == 1 ]]
    # The whole file as context, so every added line has its declaration above it.
    full=$(git diff --no-index --no-color -U"$(($(wc -l <"$old") + $(wc -l <"$new")))" "$old" "$new" | tail -n +5) || [[ $? == 1 ]]
    if [[ -z "$body" ]]; then
        row "$surface" "$baseline" unchanged
    elif awk -v lang="$lang" -f sh/api-diff/breaks.awk <<<"$full"; then
        row "$surface" "$baseline" break "$body"
    else
        row "$surface" "$baseline" additions "$body"
    fi
}

# cargo-semver-checks over every published library crate, against its newest
# crates.io release, with every public feature on. `--release-type minor` holds every
# crate to "no breaking change" whatever its version says, since the versions
# are bumped only after a cut.
#
# Both sides are documented as rustdoc JSON in one build each, sharing their
# dependencies: cargo-semver-checks would otherwise build each crate, baseline
# and current, in a workspace of its own and compile the dependencies again.
#
# Both sides resolve third-party packages to the versions in Cargo.lock wherever the release
# allows them, so a dependency's own release never reads as a change to a crate built on it.
#
# A feature whose name starts with `_` is private, as cargo-semver-checks' own
# feature heuristic has it, so a crate whose current or released version defines
# one is documented alone on both sides without it (sh/api-diff/isolated.py): in the shared
# builds, a dependent that enables it would unify it in. A released feature `X` that the current
# crate has made private as `_X`, and no longer defines publicly, is left off the baseline
# too, so the hooks it gated don't read as removed.
rust() {
    local name lib id path index version features status log target private public dir result source view body
    local crates=() libs=() versions=() ids=() current=() baseline=() relocated=() logs=()
    local -A released=() isolated=() isolated_released=() sources=() source_ids=() source_features=() documented=()
    local manifest=$out/rust/baseline/Cargo.toml
    mkdir -p "$out/rust/baseline/src"
    : >"$out/rust/baseline/src/lib.rs"
    # Its own workspace, so the repository's does not claim it.
    printf '[package]\nname = "api-diff-baseline"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n\n[workspace]\n\n[dependencies]\n' >"$manifest"
    # Cargo keeps a lockfile's versions where they satisfy the manifest and drops the rest.
    cp Cargo.lock "$out/rust/baseline/Cargo.lock"

    # Each metadata query is captured before it is read, since a process
    # substitution's failure would not stop the run and would leave crates unchecked.
    local packages snapshot old new
    local -A at_cut=() locked=()
    if [[ -n "$cut" ]]; then
        snapshot=$(git show "$cut:Cargo.lock" | python3 -c '
import sys, tomllib
for package in tomllib.load(sys.stdin.buffer)["package"]:
    if "source" not in package:
        print(package["name"], package["version"])')
        while read -r name version; do
            at_cut[$name]=$version
        done <<<"$snapshot"
    fi
    local workspace flags rustdoc_version script_hash cache key copy staged
    local i keys=() baseline_json=() hits=0 misses=0
    workspace=$(cargo metadata --locked --no-deps --format-version 1)
    target=$(jq --binary -r .target_directory <<<"$workspace")
    flags="-Z unstable-options --output-format json"
    rustdoc_version=$(rustdoc -Vv)
    script_hash=$(git hash-object sh/api-diff/run.sh sh/api-diff/isolated.py)
    cache=${XDG_CACHE_HOME:-$HOME/.cache}/moq-api-diff/rust
    mkdir -p "$cache" "$target/api-diff-baseline/cached"
    find "$cache" -maxdepth 1 -type f -mtime +30 -delete

    snapshot=$(python3 sh/api-diff/locked.py)
    while read -r name key; do
        locked[$name]=$key
    done <<<"$snapshot"

    packages=$(jq --binary -r --arg cut "$cut" '.packages[] | select(.publish != []) |
            "\(.name) \([.targets[] | select(.kind | index("lib") or index("rlib") or ($cut != "" and index("proc-macro"))) | .name][0] // "-") \([.features | keys[] | select(startswith("_"))] | tojson) \([.features | keys[] | select(startswith("_") | not)] | tojson) \(.id)"' <<<"$workspace")
    while read -r name lib private public id; do
        # A binary or a C library has no Rust API; libmoq and moq-ffi are diffed as FFI.
        [[ "$lib" != - ]] || continue
        # Any published library may be where another crate's items moved to (see reexports.py).
        source_ids[$lib]=$id
        if [[ $private == "[]" ]]; then
            source_features[$lib]=--all-features
        else
            source_features[$lib]=--features=$(jq --binary -r 'join(",")' <<<"$public")
        fi
        wanted rust "$name" || continue
        # The sparse index shards names by length: 3/k/kio, ha/ng/hang.
        case ${#name} in
            1 | 2) path=${#name}/$name ;;
            3) path=3/${name:0:1}/$name ;;
            *) path=${name:0:2}/${name:2:2}/$name ;;
        esac
        index=$out/rust/$name.index
        # Retries a timeout, a refused connection, or a 408, 429, or 5xx; anything else still fails.
        status=$(curl -sS --retry 4 --retry-connrefused -o "$index" -w '%{http_code}' "https://index.crates.io/$path")
        case "$status" in
            200) ;;
            404)
                if [[ -z "$cut" ]]; then
                    row "$name" unpublished new
                    continue
                fi
                ;;
            *)
                echo "crates.io index returned $status for $name" >&2
                exit 1
                ;;
        esac
        if [[ -n "$cut" ]]; then
            version=${at_cut[$name]:-}
        else
            # The highest release that is neither yanked nor a pre-release.
            version=$(jq --binary -rs '[.[] | select((.yanked | not) and (.vers | contains("-") | not))]
                | max_by(.vers | split(".") | map(tonumber)) | .vers' "$index")
        fi
        features=
        if [[ "$status" == 200 && -n "$version" ]]; then
            features=$(jq --binary -cs --arg v "$version" --argjson private "$private" --argjson public "$public" '.[] | select(.vers == $v)
                | (.features // {}) + (.features2 // {}) | keys
                | map(select(. as $f | ($private | index(["_" + $f]) | not) or ($public | index([$f]))))' "$index")
        fi
        # A workspace crate may have been private at the cut and published since.
        if [[ -n "$cut" && -z "$features" ]]; then
            version=
            features='[]'
        else
            printf '%s = { version = "=%s", features = %s }\n' "$name" "$version" "$features" >>"$manifest"
        fi
        # Either side's, so deleting a crate's last private feature still diffs it alone.
        # It stays out of the shared builds, which would document it only to be overwritten.
        if [[ $private != "[]" || $(jq --binary 'any(.[]; startswith("_"))' <<<"$features") == true ]]; then
            isolated[${#crates[@]}]=$(jq --binary -r 'join(",")' <<<"$public")
            isolated_released[${#crates[@]}]=$(jq --binary -c 'map(select(startswith("_") | not))' <<<"$features")
        else
            current+=(-p "$id")
        fi
        # Keep hits in the manifest so partial hits resolve the same dependencies
        # as cold builds. The cut also changes which targets count as libraries.
        i=${#crates[@]}
        if [[ -n "$version" ]]; then
            key=$(printf '%s\n' "$rustdoc_version" "$flags" "$script_hash" "$cut" "$name" "$version" \
                "$features" "${isolated_released[$i]:-}" "${locked[$name]}" | git hash-object --stdin)
            keys[i]=$cache/$key.json
            copy=$target/api-diff-baseline/cached/$name.json
            if cp "${keys[i]}" "$copy" 2>/dev/null; then
                touch -c "${keys[i]}"
                baseline_json[i]=$copy
                hits=$((hits + 1))
            else
                misses=$((misses + 1))
            fi
        fi
        crates+=("$name")
        libs+=("$lib")
        versions+=("$version")
        ids+=("$id")
    done <<<"$packages"

    # A release without a library, or with another name for it, shows here.
    if ((hits)); then
        echo "api-diff: reusing $hits cached Rust baseline(s)" >&2
    fi
    if ((misses)); then
        local metadata
        metadata=$(cargo metadata --manifest-path "$manifest" --format-version 1)
        packages=$(jq --binary -r --arg cut "$cut" '.packages[] | select(.source != null) |
            "\(.name) \(.version) \([.targets[] | select(.kind | index("lib") or index("rlib") or ($cut != "" and index("proc-macro"))) | .name][0] // "-")"' <<<"$metadata")
        while read -r name version lib; do
            released["$name $version"]=$lib
        done <<<"$packages"
    fi
    for i in "${!crates[@]}"; do
        [[ -n "${versions[i]}" ]] || continue
        if [[ -v "baseline_json[i]" ]]; then
            # A zero-byte entry records a release without a Rust library.
            [[ ! -s "${baseline_json[i]}" ]] || continue
        elif [[ "${released["${crates[$i]} ${versions[$i]}"]:--}" == - ]]; then
            staged=$(mktemp "$cache/.staged.XXXXXX")
            mv "$staged" "${keys[i]}"
        else
            if [[ ! -v "isolated[$i]" ]]; then
                baseline+=(-p "${crates[$i]}@${versions[$i]}")
            fi
            continue
        fi
        if [[ -n "$cut" ]]; then
            versions[i]=
        else
            row "${crates[$i]}" "${versions[$i]} (no library)" new
            unset "crates[$i]"
        fi
    done

    export RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS="$flags"
    # Without a `-p`, Cargo would document every default member.
    if ((${#current[@]})); then
        cargo doc --locked --no-deps --all-features "${current[@]}"
    fi
    if ((${#baseline[@]})); then
        CARGO_TARGET_DIR=$target/api-diff-baseline cargo doc --manifest-path "$manifest" --no-deps "${baseline[@]}"
    fi
    local jobs=()
    for i in "${!isolated[@]}"; do
        # Unset above when the release has no library.
        [[ -n ${crates[$i]:-} ]] || continue
        jobs+=("${libs[$i]//-/_}"$'\t'"$target/doc"$'\t'--locked$'\t'--no-deps$'\t'"--features=${isolated[$i]}"$'\t'-p$'\t'"${ids[$i]}")
        [[ -n "${versions[$i]}" && ! -v "baseline_json[i]" ]] || continue
        dir=$out/rust/baseline-${crates[$i]}
        mkdir -p "$dir/src"
        : >"$dir/src/lib.rs"
        printf '[package]\nname = "api-diff-baseline"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n\n[workspace]\n\n[dependencies]\n%s = { version = "=%s", features = %s }\n' \
            "${crates[$i]}" "${versions[$i]}" "${isolated_released[$i]}" >"$dir/Cargo.toml"
        # The same resolved versions, without unifying private features from dependents.
        cp "$out/rust/baseline/Cargo.lock" "$dir/Cargo.lock"
        lib=${released["${crates[$i]} ${versions[$i]}"]}
        jobs+=("${lib//-/_}"$'\t'"$target/api-diff-baseline/doc"$'\t'--manifest-path$'\t'"$dir/Cargo.toml"$'\t'--no-deps$'\t'-p$'\t'"${crates[$i]}@${versions[$i]}")
    done
    if ((${#jobs[@]})); then
        printf '%s\n' "${jobs[@]}" | python3 sh/api-diff/isolated.py "$target/api-diff-lanes"
    fi
    unset RUSTC_BOOTSTRAP RUSTDOCFLAGS

    for i in "${!crates[@]}"; do
        name=${crates[$i]}
        if [[ -z "${versions[$i]}" ]]; then
            rust_row "$name" "absent at $cut" new "$target/doc/${libs[$i]//-/_}.json" ""
            continue
        fi
        if [[ ! -v "baseline_json[i]" ]]; then
            lib=${released["$name ${versions[$i]}"]}
            baseline_json[i]=$target/api-diff-baseline/doc/${lib//-/_}.json
            staged=$(mktemp "$cache/.staged.XXXXXX")
            cp "${baseline_json[i]}" "$staged"
            mv "$staged" "${keys[i]}"
        fi
        old=${baseline_json[i]}
        new=$target/doc/${libs[$i]//-/_}.json
        log=$out/rust/$name.log
        status=0
        cargo semver-checks check-release --color never --release-type minor -p "$name" \
            --baseline-rustdoc "$old" --current-rustdoc "$new" >"$log" 2>&1 || status=$?
        case "$status" in
            0) rust_row "$name" "${versions[$i]}" unchanged "$new" "$old" ;;
            100)
                # cargo-semver-checks sees one crate's rustdoc JSON, where an item moved to another
                # crate and re-exported at its old path reads as removed: settled below.
                if sources[$i]=$(python3 sh/api-diff/reexports.py sources "$target/doc/${libs[$i]//-/_}.json" "$log"); then
                    relocated+=("$i")
                else
                    rust_row "$name" "${versions[$i]}" break "$new" "$old" "$(semver_body "$log")"
                fi
                ;;
            *)
                cat "$log" >&2
                echo "cargo semver-checks failed on $name with exit code $status" >&2
                exit 1
                ;;
        esac
    done

    # Each moved item against its released definition, through a view of the crate it moved to
    # that re-exports it at its old path. After every crate's own check, since documenting a
    # source with its public features alone overwrites its JSON from the shared build.
    for i in "${relocated[@]}"; do
        name=${crates[$i]}
        old=${baseline_json[i]}
        result=re-exported
        logs=("$out/rust/$name.log")
        for source in ${sources[$i]}; do
            if [[ ! -v "source_ids[$source]" ]]; then
                echo "api-diff: $name re-exports $source, which is no published library of this workspace" >&2
                result="break"
                continue
            fi
            if [[ ! -v "documented[$source]" ]]; then
                RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS="-Z unstable-options --output-format json" \
                    cargo doc --locked --no-deps "${source_features[$source]}" -p "${source_ids[$source]}"
                cp "$target/doc/$source.json" "$out/rust/source-$source.json"
                documented[$source]=1
            fi
            view=$out/rust/$name-in-$source
            if ! python3 sh/api-diff/reexports.py view "$target/doc/${libs[$i]//-/_}.json" \
                "$out/rust/source-$source.json" >"$view.json"; then
                result="break"
                continue
            fi
            status=0
            cargo semver-checks check-release --color never --release-type minor -p "$name" \
                --baseline-rustdoc "$old" \
                --current-rustdoc "$view.json" >"$view.log" 2>&1 || status=$?
            case "$status" in
                0) ;;
                100)
                    python3 sh/api-diff/reexports.py verify "$target/doc/${libs[$i]//-/_}.json" \
                        "$out/rust/source-$source.json" "$view.log" || { result="break" && logs+=("$view.log"); }
                    ;;
                *)
                    cat "$view.log" >&2
                    echo "cargo semver-checks failed on $name's items in $source with exit code $status" >&2
                    exit 1
                    ;;
            esac
        done
        # The logs fail the items a verified move settled, so only a break shows them.
        body=
        [[ "$result" != break ]] || body=$(semver_body "${logs[@]}")
        rust_row "$name" "${versions[$i]}" "$result" "$target/doc/${libs[$i]//-/_}.json" "$old" "$body"
    done
}

# Keep semver-checks authoritative for breaks, even when a crate also gained items.
rust_row() {
    local name=$1 version=$2 result=$3 new=$4 old=$5 body=${6:-} diff
    if [[ -n "$cut" ]]; then
        diff=$(python3 sh/api-diff/rustdoc-additions.py "$new" ${old:+"$old"})
        if [[ -n "$diff" ]]; then
            [[ "$result" != unchanged ]] || result=additions
            body="${body:+$body$'\n\n'}$diff"
        fi
    fi
    row "$name" "$version" "$result" "$body" text
}

# Each failed lint's title and the items it failed on in the semver-checks logs, with
# paths relative to the checkout or the crates.io source.
semver_body() {
    grep -hvE '^ *(Parsing|Parsed|Checked|Finished) ' "$@" |
        sed -E "/^Description:$/,/^ +impl: /d; s|$root/||g; s|[^ ]*/registry/src/[^/]+/||g"
}

# Each published `@moq/*` package's committed API reports against reports this
# checkout's renderer (js/common/api.ts) draws from the base branch's source, so
# a change to the renderer never reads as a change to the API. `just check`
# checks the committed reports against the code on every PR.
js() {
    require_base
    local manifest dir name file entry surface key cache staged
    # The baseline depends only on the base's source and this checkout's renderer and its
    # install, so a persistent runner keeps one per pair and renders again only when either
    # moves. Entries unused for 30 days go.
    # patches/ holds the patches Bun applies, which bun.lock names only by path; it may be empty.
    key=$(git rev-parse "$base^{commit}")-$(
        shopt -s nullglob
        cat js/common/*.ts js/common/package.json package.json bun.lock patches/* sh/api-diff/run.sh | git hash-object --stdin
    )
    cache=${XDG_CACHE_HOME:-$HOME/.cache}/moq-api-diff/js
    mkdir -p "$cache" "$out/js"
    find "$cache" -mindepth 1 -maxdepth 1 -mtime +30 -exec rm -rf {} +
    if [[ -d "$cache/$key" ]]; then
        echo "api-diff: reusing the JS baseline rendered from $base" >&2
        touch "$cache/$key"
        cp -R "$cache/$key" "$out/js/baseline"
    else
        # The renderer imports TypeDoc from this checkout's install, which a fresh runner lacks. The
        # current checkout uses the coordinated full install shared with other readers.
        uv run --no-project python sh/js/install.py frozen >&2
        # Not local: the trap runs after a failure has unwound this function's locals.
        checkout=$out/js/checkout
        # A run killed before its trap leaves the worktree registered, as on a
        # persistent runner, which would refuse this add.
        git worktree prune
        git worktree add --detach "$checkout" "$base" >&2
        trap 'git worktree remove --force "$checkout"' EXIT
        (cd "$checkout" && bun install --frozen-lockfile --ignore-scripts) >&2
        bun js/common/api.ts baseline "$checkout" "$out/js/baseline"
        git worktree remove --force "$checkout"
        trap - EXIT
        # Staged beside the entry and renamed into place, so a concurrent run on the same
        # host never reads a partial one; when another run got there first, its copy stays.
        staged=$(mktemp -d "$cache/.staged.XXXXXX")
        cp -R "$out/js/baseline/." "$staged"
        mv -T "$staged" "$cache/$key" 2>/dev/null || rm -rf "$staged"
    fi
    # A package published at either end is compared, so one deleted or made private since the
    # baseline reads as removed instead of dropping out of the loop.
    local -A js_dirs=() js_versions=()
    local published='.scripts.release and (.private | not)' manifests
    for manifest in js/*/package.json; do
        jq --binary -e "$published" "$manifest" >/dev/null || continue
        name=$(jq --binary -r .name "$manifest")
        js_dirs[$name]=${manifest%/package.json}
        js_versions[$name]=-
    done
    # Packages moved to another repository, which owns their API from then on.
    # Temporary: delete each entry once the baseline no longer has the package.
    local -A moved=(["@moq/obs"]=moq-dev/obs)
    # Captured first, since a process substitution's failure would not stop the run.
    manifests=$(git ls-tree -r --name-only "$base" -- js | grep -E '^js/[^/]+/package\.json$' || true)
    while read -r manifest; do
        [[ -n "$manifest" ]] || continue
        entry=$(git show "$base:$manifest")
        jq --binary -e "$published" <<<"$entry" >/dev/null || continue
        name=$(jq --binary -r .name <<<"$entry")
        if [[ -n "${moved[$name]:-}" ]]; then
            echo "api-diff: $name moved to ${moved[$name]}; skipped" >&2
            continue
        fi
        js_versions[$name]=$(jq --binary -r .version <<<"$entry")
    done <<<"$manifests"
    # Sorted, since an associative array iterates in hash order and the report's rows should not shuffle.
    while read -r name; do
        wanted js "$name" || continue
        dir=${js_dirs[$name]:-/nonexistent}
        while read -r file; do
            entry=${file%.api.md}
            surface=$name/$entry
            [[ "$entry" != index ]] || surface=$name
            compare js "$surface" "${js_versions[$name]}" "$out/js/baseline/$name/$file" "$dir/api/$file"
        done < <(find "$out/js/baseline/$name" "$dir/api" -name '*.api.md' -printf '%f\n' 2>/dev/null | sort -u)
    done < <(printf '%s\n' "${!js_versions[@]}" | LC_ALL=C sort)
}

ffi() {
    sh/api-diff/ffi.sh "$out/ffi" ${minor:+--since-minor "$minor"}
    local surface baseline file
    while IFS=$'\t' read -r surface baseline file; do
        compare ffi "$surface" "$baseline" "$out/ffi/baseline/$file" "$out/ffi/current/$file"
    done <"$out/ffi/surfaces.tsv"
}

# Each published package's minimum runtime or toolchain; one row when none moved.
floors() {
    require_base
    # Captured first, since a process substitution's failure would not stop the run.
    local moved surface baseline result
    moved=$(python3 sh/api-diff/floors.py "$base")
    if [[ -z "$moved" ]]; then
        row "runtime floors" "$base" unchanged
        return
    fi
    while IFS=$'\t' read -r surface baseline result; do
        row "$surface" "$baseline" "$result"
    done <<<"$moved"
}

for backend in "${backends[@]}"; do
    echo "api-diff: $backend" >&2
    "$backend"
done

{
    echo "# Public API diff"
    echo
    if [[ -n "$cut" ]]; then
        echo "Public API changes since $cut (JS baseline: $base)."
    else
        echo "Each surface against its last published release. Feature PRs mark breaks with ! and describe migration in Impact; the breaking cut writes MIGRATE.md sections. A backport must have no API breaks."
    fi
    if [[ -n "$changed" ]]; then
        echo
        echo "Only the surfaces the diff since $changed can change: ${backends[*]:-none}."
    fi
    echo
    cat "$summary"
    if [[ -s "$details" ]]; then
        echo
        echo "## Changes"
        cat "$details"
    fi
} >"$out/report.md"
cat "$out/report.md"

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    # The job summary holds 1 MiB; a cut's full report can exceed it.
    if (($(wc -c <"$out/report.md") < 1000000)); then
        cat "$out/report.md" >>"$GITHUB_STEP_SUMMARY"
    else
        { cat "$summary" && echo && echo "The full report is in the api-diff artifact."; } >>"$GITHUB_STEP_SUMMARY"
    fi
fi

if [[ -n "$deny" ]] && grep -q '| break |$' "$summary"; then
    echo "api-diff: a published API or runtime floor changed incompatibly; backports must keep it" >&2
    exit 1
fi
